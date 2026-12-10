//! The kernel object registry: reference-counted objects with generation-checked ids.
//!
//! Every handle, and every handle in flight inside a channel message, holds one
//! reference to its object. When the last reference is released the object is
//! destroyed: the references it held are released in turn (iteratively, with a
//! worklist, so a deeply nested chain cannot overflow the kernel stack), and its
//! peer, if any, is told it is gone. Reference counting cannot free a *cycle* of
//! objects that hold each other (two channel endpoints queued in each other's
//! channels, with no handle to either); [`Registry::sweep`] frees those by
//! reachability from a set of roots (decision OD37).

use crate::chunkvec::ChunkVec;
use crate::job::JobId;
use crate::observe::Answer;
use core::sync::atomic::{
    AtomicBool, AtomicU64, AtomicU8, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
};

/// Make sure `v` can hold `want` elements without growing again (amortised: the head doubles, then a block at a time: OD227 point 7).
fn reserve_to<V>(v: &mut ChunkVec<V>, want: usize) -> Result<(), abi::status::Status> {
    if v.capacity() < want {
        v.try_reserve(want.saturating_sub(v.len()))
            .map_err(|_| abi::status::Status::NoMemory)?;
    }
    Ok(())
}

/// The object count above which `needs_sweep` is true until the first sweep.
const SWEEP_MIN: usize = 256;

/// An object id: a slot and the generation of that slot, so an id to a destroyed
/// object never resolves to whatever reuses the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjId {
    index: u32,
    gen: u64,
}

/// Two distinct objects one operation touches, **in `ObjId` order** (OSP1, SCHED-SMP-SPEC 3.13): `lo` below `hi`. It is the order their locks are taken in once
/// each object has one (OD276, two instances ascending), so an operation that works on two objects names them as a pair, whichever of them is the one it writes
/// to, and never as a first and a second by role. Made once, by [`ObjPair::new`], and read by `lo`, `hi` and `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjPair {
    lo: ObjId,
    hi: ObjId,
}

impl ObjPair {
    /// The pair of `a` and `b`, ascending. They are two objects: the same object twice is a caller's bug (a channel end is never its own peer; a port is never
    /// bound to itself).
    pub fn new(a: ObjId, b: ObjId) -> ObjPair {
        debug_assert!(a != b, "a pair of two objects");
        if a <= b {
            ObjPair { lo: a, hi: b }
        } else {
            ObjPair { lo: b, hi: a }
        }
    }

    /// The lower id: the object whose lock is taken first.
    pub fn lo(self) -> ObjId {
        self.lo
    }

    /// The higher id: the object whose lock is taken second.
    pub fn hi(self) -> ObjId {
        self.hi
    }

    /// The one of the pair that is not `x`.
    pub fn other(self, x: ObjId) -> ObjId {
        debug_assert!(x == self.lo || x == self.hi, "x is of the pair");
        if x == self.lo {
            self.hi
        } else {
            self.lo
        }
    }
}

/// An operation from one object to another (a message written to the peer's queue, a binding of an object to a port): the pair in `ObjId` order, and which of
/// the two the operation writes to. `from` is the object the caller's handle named; `to` is the one that changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairTo {
    pair: ObjPair,
    to: ObjId,
}

impl PairTo {
    /// The operation from `from` to `to` (two objects).
    pub fn new(from: ObjId, to: ObjId) -> PairTo {
        PairTo {
            pair: ObjPair::new(from, to),
            to,
        }
    }

    /// The two objects, in `ObjId` order.
    pub fn pair(&self) -> ObjPair {
        self.pair
    }

    /// The object the operation writes to.
    pub fn to(&self) -> ObjId {
        self.to
    }

    /// The object the operation came from.
    pub fn from(&self) -> ObjId {
        self.pair.other(self.to)
    }
}

impl ObjId {
    /// The id from its two parts (the published copy of a handle table's slot keeps them in atomic words, OSP3).
    pub(crate) fn from_parts(index: u32, gen: u64) -> ObjId {
        ObjId { index, gen }
    }

    pub(crate) fn index(self) -> u32 {
        self.index
    }

    pub(crate) fn gen(self) -> u64 {
        self.gen
    }

    /// A word to hash the id by (the wait table's buckets).
    pub fn hash_bits(self) -> u64 {
        u64::from(self.index) ^ self.gen.rotate_left(32)
    }

    /// The id as two words (a name kept outside the registry, such as a device domain's tag for its faults: IOMMU6).
    pub fn to_words(self) -> [u64; 2] {
        [u64::from(self.index), self.gen]
    }

    /// An id from `to_words`; any other pair names no live object (the registry checks the slot's generation), or `None` if it
    /// cannot be an id at all.
    pub fn from_words(w: [u64; 2]) -> Option<ObjId> {
        Some(ObjId {
            index: u32::try_from(w[0]).ok()?,
            gen: w[1],
        })
    }
}

/// What the registry needs from the objects it stores.
pub trait Object: Send + 'static {
    /// What a slot keeps under its second lock (class `Portq`, OSP4): a port's queue, `()` for every other kind of registry.
    type Q: Default + Send + 'static;
    /// The per-kind rights an object of this kind may be given (the bits of `abi::rights::KIND_MASK` it uses); the generic range is open to every
    /// kind. The default is every per-kind bit (a test object with no kind). `handle_duplicate` and `handle_replace` refuse a word with a bit outside
    /// it (AC2, INVARIANTS H3).
    fn kind_rights_mask(&self) -> u32 {
        abi::rights::KIND_MASK
    }
    /// The ids this object holds references to (queued handles, for a channel), each given to `out`.
    fn held(&self, out: &mut dyn FnMut(ObjId));
    /// How many ids `held` would push.
    fn held_count(&self) -> usize {
        0
    }
    /// Take up to `out.len()` of the references this object holds out of its body (ORG1: a destroyed object's, paid a few at a time by its destroyer's dying list,
    /// [`crate::dying::Dying`]): each is written to `out`, and no longer held by the body (`held`, `held_count` do not show it). Returns how many; 0 when the body
    /// holds none. Never changes what `meter`, `charged_bytes` and `record_bytes` say: the destruction counted those when it began.
    fn take_held(&mut self, _out: &mut [ObjId]) -> usize {
        0
    }
    /// The object this one is paired with, if any (a channel's other end). A peer
    /// reference is *weak*: it does not keep the peer alive.
    fn peer(&self) -> Option<ObjId> {
        None
    }
    /// Called when the peer has been destroyed.
    fn peer_destroyed(&mut self) {}
    /// The owner's watch of this object's peer (KSC4), while it is armed: `(kind, tag)`. When the peer is destroyed the registry counts it under `kind`
    /// (`Shared::dead_peers`, ORG1: a counter, no log), so the owner's reaper looks at the objects it keeps once for the deaths since its last look.
    /// `peer_destroyed` disarms it.
    fn close_watch(&self) -> Option<(usize, u64)> {
        None
    }
    /// The objects this one watches (a port's bound objects, L21c), each with the slot of the binding that names it (OF3): called when it is destroyed, so that
    /// their `watchers` counts and the reverse index go back down.
    fn for_each_watched(&self, _f: &mut dyn FnMut(ObjId, u32)) {}
    /// The signals of a bound object changed (it was touched), or it died (`None`): the binding in `slot` of this object, a port, takes note (OF3: the port's
    /// ready list follows its bindings). Called by `Registry::settle`'s cascade (`kcore::observe`) with the object's signals as they are now.
    /// `asserted` is what the mutation asserted of the object's signals (WOB3: the bits it wrote to 1, a rise or not), which an EDGE binding accumulates.
    /// Returns whether the port's ready list changed.
    fn binding_signals(&mut self, _slot: u32, _signals: Option<u32>, _asserted: u32) -> bool {
        false
    }
    /// The signal word this object shows, from its own state and its peer's (if it has one and it is live) (WOB1: what the stored word of an observing
    /// registry is kept equal to; a timer's signal is in its own body, OSP4). The default shows none.
    fn signal_word(&self, _peer: Option<&Self>) -> u32 {
        0
    }
    /// The calls waiting on this object (a channel end's, `kcore::observe::CallMap`, OSP4 phase 2: kept in the end's body, under its lock). None for
    /// any other kind.
    fn call_map(&mut self) -> Option<&mut crate::observe::CallMap> {
        None
    }
    /// `call_map`, to read.
    fn call_map_ref(&self) -> Option<&crate::observe::CallMap> {
        None
    }
    /// Would a read of a reply numbered `txid` find one now (a channel end's: a queued message with that number that no read holds; OSP4 part 3, review
    /// M1)? `None` for any other kind: a call's wait then goes by its entry's count.
    fn reply_ready(&self, _txid: u32) -> Option<bool> {
        None
    }
    /// What the object keeps under its second lock (a port's ready list, OSP4): its waiters and their stored word, when it keeps them there (`None`:
    /// they are in the slot). A registry asks only of an object that `is_port`.
    fn q_list(_q: &mut Self::Q) -> Option<(&mut crate::obsrec::ObsList, &mut u32)> {
        None
    }
    /// The signal word what `Q` keeps shows (a port's READABLE), when it is the object's (`None`: the word is `signal_word`'s).
    fn q_word(_q: &Self::Q) -> Option<u32> {
        None
    }
    /// `binding_signals` of what `Q` keeps (a port's bindings, OF3).
    fn q_binding_signals(
        _q: &mut Self::Q,
        _slot: u32,
        _signals: Option<u32>,
        _asserted: u32,
    ) -> bool {
        false
    }
    /// `for_each_watched` of what `Q` keeps.
    fn q_for_each_watched(_q: &Self::Q, _f: &mut dyn FnMut(ObjId, u32)) {}
    /// `meter` and `charged_bytes` of what `Q` keeps.
    fn q_meter(_q: &Self::Q) -> usize {
        0
    }
    fn q_charged(_q: &Self::Q) -> usize {
        0
    }
    /// Is this object a port (a port's notice has room in the registry's answer, WOB1)?
    fn is_port(&self) -> bool {
        false
    }
    /// Does destroying this object require work the registry cannot do (freeing a VMO's pages, killing a process)? If so the body is handed to the destroyer
    /// ([`crate::dying::Dying::take_cleanup`]) once the destruction is done, to run the owner's cleanup in its own context with no lock held (ORG1: no graveyard).
    fn needs_cleanup(&self) -> bool {
        false
    }
    /// Bytes of kernel memory this object holds on behalf of its user (queued data), counted
    /// in the registry's `meter` so a global budget can be enforced.
    fn meter(&self) -> usize {
        0
    }
    /// The part of `meter()` that is charged to the object's job (queued data; not, for example,
    /// a port's bindings, which are bounded by the object quota and counted globally only).
    fn charged_bytes(&self) -> usize {
        0
    }
    /// The kernel heap the object's kind holds beyond its body and queued data (a VMO's slot and page index), charged to the job as `KernelBytes` with the
    /// object and credited with it (T294).
    fn record_bytes(&self) -> u64 {
        0
    }
    /// The key under which this object is listed while it lives, if its signals are kept by its owner from state outside the registry (a pressure
    /// object's level; a job object is not listed since JBO1: its job's head names it): the owner finds the objects of one key
    /// ([`Registry::tracked_next`]) when that state changes, without a walk of every object.
    fn track_key(&self) -> Option<u64> {
        None
    }
    /// The timer state this object holds, if it is a timer (OF1, OSP4): the registry takes its entry out of its hart's queue (and the CPU list) with the
    /// object, in the section that destroys the object, so a destroyed timer is in no queue.
    fn timer(&self) -> Option<&crate::timer::Timer> {
        None
    }
    /// May the object's destruction run with no `&mut Registry` (OSP5, [`release_hot`]): its kind has nothing for the full path to do when it goes (no
    /// teardown of the owner's, no CPU-clock list, no tracking). The default is no. Whether it holds references (queued handles) or is watched
    /// (KSC4) is asked apart, on every kind.
    fn hot_destroyable(&self) -> bool {
        false
    }
}

/// An object's list of the port bindings that name it (`Slot::binds`): (port, the binding's slot in the port), ordered.
pub(crate) type Binds = crate::fbox::FBox<crate::fmap::FMap<(ObjId, u32), ()>>;

pub struct Slot<T> {
    pub(crate) gen: u64,
    /// The object's kernel id (`Registry::koid`): a counter from 1 assigned at creation, never reused (CNT1).
    koid: u64,
    /// The counted references. **0 with a body in the slot: the slot is *dying*** (ORG1): its generation moved on and it is published not live; its body stays
    /// to be paid off by its destroyer's list (`crate::dying`), and no id names it.
    pub(crate) refs: u32,
    pub(crate) obj: Option<T>,
    /// The job this object is charged to (S4.5c), if it is charged at all. When the object is
    /// destroyed, one object and the bytes it still held are credited to that job at once (LGS3: `Registry::credit_now`).
    job: Option<JobId>,
    /// How many port bindings name this object (L21c): a handle removed to an object that no port binds needs no look at the ports. It can run
    /// high (a port that died with its bindings does not hand them back), never low.
    pub(crate) watchers: u32,
    /// The port bindings that name this object, as (port, the binding's slot in the port), in that order (KT9, T177, OF3; OSP4 phase 2: the object's own
    /// list, under its lock, where the registry-wide index `bound_by` was): a touch of the object tells exactly these. Room is made at the bind
    /// (`Registry::bound_reserve`), so adding allocates nothing; an entry of a port that died is removed by the port's destruction. An ordered map in
    /// chunks, made at the first bind (most objects are bound by nothing): no block of it grows past `BLOCK_BYTES` however many ports bind the
    /// object (OD227 point 7). An add or a removal finds its place in O(log n) and moves at most `fmap::CHUNK` entries; one that splits, frees or
    /// merges a chunk also shifts the list of chunks, O(n / CHUNK) (in blocks: no allocation on removal).
    pub(crate) binds: Option<Binds>,
    /// Binders that have reserved room in `binds` and not joined or given it back yet (ORG2, P2b): each `Registry::bound_reserve` adds one and makes room for
    /// that many inserts, each join (`View::tell_bound`) or `bound_unreserve` takes one, so two binders each hold a unit of their own, and neither's insert
    /// finds the other's room taken. Under the slot's lock with the list.
    pub(crate) bind_reserved: u32,
    /// The stored signal word (WOB1: kept equal to what the object's state derives by `Registry::settle`, in a registry that observes) and the list of the
    /// observers waiting on the object (`kcore::observe`): head and tail records, `NIL` for none.
    pub(crate) sig: u32,
    pub(crate) ol: crate::obsrec::ObsList,
}

impl<T> Slot<T> {
    /// The object's counted references (OSP6: the in-flight collector compares them with its in-flight count).
    pub(crate) fn refs(&self) -> u32 {
        self.refs
    }

    /// The job the object is charged to, if any (a mutation under the slot's lock charges or credits it in the same take).
    pub(crate) fn job(&self) -> Option<JobId> {
        self.job
    }

    /// Does the slot hold an object that is alive (a body and a counted reference)? A body with none is a dying object's (`refs`).
    pub(crate) fn is_live(&self) -> bool {
        self.obj.is_some() && self.refs > 0
    }

    /// A slot that holds nothing (generation 0): what a store of cells fills a new block with before the registry places objects in it.
    pub fn vacant() -> Slot<T> {
        Slot {
            gen: 0,
            koid: 0,
            refs: 0,
            obj: None,
            job: None,
            watchers: 0,
            binds: None,
            bind_reserved: 0,
            sig: 0,
            ol: crate::obsrec::ObsList::EMPTY,
        }
    }
}

/// The store of a registry's slots (OSP4, OD276, SCHED-SMP-SPEC amendment of 2026-12-04 (b)): each slot in a cell of its own, at an address that never
/// changes once made, behind **its own lock** (class `Obj`, the instance is the slot's index, two at once only in ascending index), with a second lock
/// for what [`Object::Q`] keeps (class `Portq`), and two words any hart may read with no lock: the published generation of a live slot and the sweep's
/// mark. The kernel's store is `klock::objcells::SpinCells`; the host tests' is `StdCells` (feature `std-cells`).
///
/// The trait is object safe (`Registry` holds `Arc<dyn SlotCells<T>>`): a slot is reached only inside a closure, which runs with its lock held.
/// A closure must not reach the same slot again (a second take of a lock: a panic or a deadlock), nor take a second slot of a lower index.
pub trait SlotCells<T: Object>: Send + Sync {
    /// Slots made so far (every chunk made: [`SlotCells::chunks`] times the store's chunk size): every index below it names a cell. A cell made and
    /// never handed out holds nothing (koid 0, generation 0).
    fn len(&self) -> usize;
    /// No slot made yet.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// A vacant slot's index, the caller's alone until it gives it back or places an object in it (OSP5): from this hart's cache of free slots,
    /// refilled a batch at a time from the store's shared list, or a chunk of the table grown now (under the growth lock, once per chunk) when the
    /// list is empty. `None` only when the growth failed for memory. A slot that was never handed out before holds koid 0 ([`Slot::vacant`]).
    fn take_free(&self) -> Option<u32>;
    /// Give back a vacant slot no reader can hold (one taken and never published, or one the epoch reclaimed): to this hart's cache, which drains a
    /// batch to the shared list when full.
    fn give_free(&self, i: u32);
    /// A slot whose object was just destroyed (its generation moved on, published not live): it is handed out again only when no reader that may have
    /// seen the old object is left. The kernel's store retires it through the epoch domain, which gives it to [`SlotCells::give_free`] on the hart
    /// that reclaims it two epochs later; a store with no epoch (the host's, one thread of control) gives it back at once.
    fn retire_free(&self, i: u32);
    /// Chunks of the table made so far (machine-wide: `debug_stat` 342; a growth takes the growth lock once per chunk).
    fn chunks(&self) -> usize;
    /// The generation of slot `i` if it holds an object (published by [`SlotCells::publish`]; read with no lock).
    fn published(&self, i: u32) -> Option<u64>;
    /// Publish slot `i`'s state: it holds an object of generation `gen` (`live`), or it holds none.
    fn publish(&self, i: u32, gen: u64, live: bool);
    /// The sweep's mark of slot `i` (read with no lock).
    fn mark(&self, i: u32) -> u64;
    /// Set slot `i`'s mark to `m`; the mark it had.
    fn swap_mark(&self, i: u32, m: u64) -> u64;
    /// Set slot `i`'s mark to `new` if it is `cur` (one compare-and-swap, `SeqCst`): whether it was (OSP6: the in-flight collector's candidate mark
    /// and its barrier, [`CAND`]). False for an index past `len`.
    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool;
    /// Run `f` on slot `i`'s collector words ([`Aux`], OSP6: read and written with no lock), if the slot is made. Takes no lock (a store whose cells sit
    /// behind a list's lock takes it to find the cell, as `mark` does).
    fn aux(&self, i: u32, f: &mut dyn FnMut(&Aux));
    /// Run `f` on slot `i` under its lock (`f` is not run for an index past `len`).
    fn with(&self, i: u32, f: &mut dyn FnMut(&mut Slot<T>));
    /// Run `f` on slots `lo` and `hi`, both locked, the lower first. `lo < hi` or a panic, in every build.
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<T>, &mut Slot<T>));
    /// Run `f` on what slot `i`'s second lock keeps (class `Portq`), with the stamp of the object that owns it ([`QCell`]): only the registry's own
    /// open, close and checked reach ([`SlotCells::with_q_of`]) use it.
    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<T::Q>));
    /// Run `f` on what live object `id`'s second lock keeps, if it is still `id`'s: the check is made under the lock (the stamp is set and cleared
    /// under it, [`QCell`]), so a port that died, or a slot used again since `id` was read, is never reached. Whether `f` ran.
    fn with_q_of(&self, id: ObjId, f: &mut dyn FnMut(&mut T::Q)) -> bool {
        let mut ran = false;
        self.with_qcell(id.index, &mut |c| {
            if c.owner == Some(id.gen) {
                f(&mut c.q);
                ran = true;
            }
        });
        ran
    }
}

/// What a slot keeps under its second lock (class `Portq`): [`Object::Q`], stamped with the generation of the live object that owns it (OSP4 review,
/// finding 3). The stamp is set when the object's state is put there (`Registry::q_open`, the port's creation) and cleared when the object's
/// destruction takes it out, both under the lock, so a user of the second lock checks liveness under the lock it works under: after `OBJ0` goes, a
/// port destroyed (or its slot used again) between a caller's look at the published generation and its take of `PORTQ` is not touched.
#[derive(Default)]
pub struct QCell<Q> {
    owner: Option<u64>,
    q: Q,
}

impl<Q: Default> QCell<Q> {
    /// `q` is the state of the object of generation `gen` now (what was there is dropped).
    pub fn open(&mut self, gen: u64, q: Q) {
        self.q = q;
        self.owner = Some(gen);
    }

    /// The state taken out (left empty) and the stamp cleared: no object owns it.
    pub fn close(&mut self) -> Q {
        self.owner = None;
        core::mem::take(&mut self.q)
    }

    /// The generation of the object that owns it, if any.
    pub fn owner(&self) -> Option<u64> {
        self.owner
    }
}

/// A cell's words for the in-flight collector (OSP6, OD324, INVARIANTS SW1 and IF1), each an atomic read and written with no lock:
/// * `infl`: how many of the object's counted references sit in queued messages (the low 31 bits), and [`LISTED`]: the cell is on a list of the
///   collector's (the shared one, `Shared::ihead`, or the collector's own, `collect::Pass`), so a count that rises from zero pushes it at most once;
/// * `ilink`: the next cell on that list (the list's owner alone writes it: a writer that set `LISTED`, or the collector);
/// * `glink`: the next cell on the stack of objects the barrier or the collector made live during a pass (`Shared::ghead`);
/// * `gc`: the pass's count of a candidate's references not yet seen to come from another candidate (trial deletion's).
pub struct Aux {
    pub(crate) infl: crate::sync::AtomicU32,
    pub(crate) ilink: crate::sync::AtomicU32,
    pub(crate) glink: crate::sync::AtomicU32,
    pub(crate) gc: crate::sync::AtomicU32,
    /// `dlink`: the next slot on a call's dying list ([`crate::dying::Dying`], ORG1): written and read only by the call that owns the list, while the slot's
    /// object is dying (the slot is on no free list then).
    pub(crate) dlink: crate::sync::AtomicU32,
}

impl Aux {
    /// The words of a cell that was never used: no references in flight, on no list.
    pub fn new() -> Aux {
        Aux {
            infl: crate::sync::AtomicU32::new(0),
            ilink: crate::sync::AtomicU32::new(NIL),
            glink: crate::sync::AtomicU32::new(NIL),
            gc: crate::sync::AtomicU32::new(0),
            dlink: crate::sync::AtomicU32::new(NIL),
        }
    }
}

impl Default for Aux {
    fn default() -> Self {
        Aux::new()
    }
}

/// Which of a cell's links ([`Aux`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    /// `ilink`: the lists of cells with references in flight.
    Infl,
    /// `glink`: the stack of candidates made live.
    Grey,
    /// `dlink`: a call's dying list (ORG1).
    Dying,
}

impl Link {
    fn of(self, a: &Aux) -> &crate::sync::AtomicU32 {
        match self {
            Link::Infl => &a.ilink,
            Link::Grey => &a.glink,
            Link::Dying => &a.dlink,
        }
    }
}

/// KSC6's trigger kept (the negative control `fault-collect-live-trigger`): the live objects against a threshold of twice the live count, not the
/// objects in flight (OSP6).
pub const LIVE_TRIGGER: bool = cfg!(feature = "fault-collect-live-trigger");

/// The end of a list through the cells' links ([`Aux`]).
pub const NIL: u32 = u32::MAX;
/// The bit of [`Aux`]'s `infl` that says the cell is on a list of the collector's.
pub const LISTED: u32 = 1 << 31;
/// The count part of `infl`.
pub const INFL_COUNT: u32 = LISTED - 1;

/// `f` on slot `i`'s collector words ([`SlotCells::aux`]); `None` when the slot is not made.
pub(crate) fn aux_do<T: Object, R>(
    cells: &dyn SlotCells<T>,
    i: u32,
    f: impl FnOnce(&Aux) -> R,
) -> Option<R> {
    let mut f = Some(f);
    let mut out = None;
    cells.aux(i, &mut |a| {
        if let Some(f) = f.take() {
            out = Some(f(a));
        }
    });
    out
}

/// The last generation a slot may hold an object at (CNT1: a slot that reaches it is retired when that object dies, never wrapped). Half the `u64`
/// range, so the published word ([`pub_word`]) holds a generation and the live bit in one atomic word.
pub const GEN_LAST: u64 = u64::MAX >> 1;

/// The live bit of a published word.
const PUB_LIVE: u64 = 1 << 63;

/// The word a store of cells publishes for slot state (`gen`, `live`): one atomic word, so a reader with no lock never pairs one state's liveness
/// with another's generation (OSP4 review).
pub const fn pub_word(gen: u64, live: bool) -> u64 {
    let g = if gen > GEN_LAST { GEN_LAST } else { gen };
    if live {
        g | PUB_LIVE
    } else {
        g
    }
}

/// The generation of a live slot from its published word ([`pub_word`]), `None` when it holds no object.
pub const fn pub_gen(word: u64) -> Option<u64> {
    if word & PUB_LIVE != 0 {
        Some(word & !PUB_LIVE)
    } else {
        None
    }
}

/// Bytes of bookkeeping the registry keeps around each object (its slot: generation, koid, count, the job the object is charged to), for the
/// kernel-byte charge of an object (MM5).
pub const SLOT_OVERHEAD: usize = core::mem::size_of::<Slot<()>>() + core::mem::size_of::<u64>(); // (the mark, kept in the cell since OSP4)

/// What a handle table's moves need of the registry (the sweep's barrier, SW1, and the note of a removed handle, L21c): the registry itself (its `&mut`
/// paths, under `OBJ0`: the object marked black and put on the marker's list) or a view over a caller's answer (`kcore::observe::View`: the object
/// shaded grey, and the removal's wakes and binding notes collected in the answer). `HandleTable::insert`, `detach_for_transfer`, `finish_transfer`,
/// `take_back` and `remove_for_transfer` take either.
pub trait Barrier {
    /// SW1: the object of a handle made or moved is reached by a running sweep.
    fn shade(&mut self, id: ObjId);
    /// KSC6: a handle went into a queue (an event that can make garbage).
    fn note_transfer(&mut self);
    /// A handle to `obj` was removed from table `table` (its value `handle`): the observers registered through it are woken and, when some port binds
    /// the object, the bindings made through it are noted for ending.
    fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64);
}

impl<B: Barrier + ?Sized> Barrier for &mut B {
    fn shade(&mut self, id: ObjId) {
        (**self).shade(id);
    }
    fn note_transfer(&mut self) {
        (**self).note_transfer();
    }
    fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        (**self).handle_gone(obj, table, handle);
    }
}

impl<T: Object> Barrier for ObjsCx<'_, T> {
    fn shade(&mut self, id: ObjId) {
        Registry::shade(self.reg, id);
    }
    fn note_transfer(&mut self) {
        Registry::note_transfer(self.reg);
    }
    fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        ObjsCx::handle_gone(self, obj, table, handle);
    }
}

impl<T: Object> core::ops::Deref for Owned<T> {
    type Target = Registry<T>;
    fn deref(&self) -> &Registry<T> {
        &self.reg
    }
}

impl<T: Object> Barrier for Owned<T> {
    fn shade(&mut self, id: ObjId) {
        self.cx().shade(id);
    }
    fn note_transfer(&mut self) {
        self.cx().note_transfer();
    }
    fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        self.cx().handle_gone(obj, table, handle);
    }
}

impl<T: Object> Shared<T> {
    /// Room for one more binding of `obj` (an R point: `port_bind`): in its own list (made at its first bind), **for this binder alone** (ORG2, P2b): the
    /// object's count of reserved units goes up by one and the list has room for that many inserts, so two binders at once each hold a unit and neither
    /// insert finds the other's room taken. The unit is consumed by the join (`ObjsCx::bound_add`) or given back ([`Registry::bound_unreserve`]). A cascade
    /// walks the list under the object's lock and needs no room of its own (OSP4 part 3). Not live: nothing reserved, `Ok`.
    pub fn bound_reserve(&self, obj: ObjId) -> Result<(), crate::fmap::NoMem> {
        with_slot_in(&*self.cells, obj, |s| {
            if s.binds.is_none() {
                s.binds = Some(
                    crate::fbox::FBox::try_new(crate::fmap::FMap::new())
                        .map_err(|_| crate::fmap::NoMem)?,
                );
            }
            let want = s.bind_reserved.saturating_add(1);
            let b = s.binds.as_mut().ok_or(crate::fmap::NoMem)?;
            b.reserve(want as usize)?;
            s.bind_reserved = want;
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    /// A unit [`Registry::bound_reserve`] made that no join used (the bind was refused, or the port went): given back. A no-op for an object that is gone
    /// (its slot's count starts again when a new object is placed in it).
    pub fn bound_unreserve(&self, obj: ObjId) {
        with_slot_in(&*self.cells, obj, |s| {
            s.bind_reserved = s.bind_reserved.saturating_sub(1);
        });
    }

    /// The removal of one binding of `obj` from `port`, in **one take** (ORG2, P2c, P2e): `obj`'s lock, and `port`'s second lock under it (the order: an
    /// object's lock may take its ports' `PORTQ`). `f` runs on the port's queue first: it looks again at the binding it means to end (its slot's generation,
    /// its key and its object, or that it is still dead) and, if it is still that binding, frees it and says so (`Some`); then, in the same take, the entry
    /// leaves `obj`'s list and its count of watchers. So no cascade of `obj` (which takes the same lock) tells a slot the port has freed, and a slot the list
    /// still names is never free. `None` when `f` did not take the binding out (another call ended it first, or the port is gone: the port's destruction
    /// removes the entries of a port that died); then nothing changed.
    pub fn with_bound_pair<R>(
        &self,
        obj: ObjId,
        port: ObjId,
        slot: u32,
        f: impl FnOnce(&mut T::Q) -> Option<R>,
    ) -> Option<R> {
        let cells = &*self.cells;
        let mut f = Some(f);
        let mut out = None;
        let reached = with_binds_in(cells, obj, |s| {
            cells.with_q_of(port, &mut |q| {
                if let Some(f) = f.take() {
                    out = f(q);
                }
            });
            if out.is_some()
                && s.binds
                    .as_mut()
                    .and_then(|b| b.remove(&(port, slot)))
                    .is_some()
            {
                s.watchers = s.watchers.saturating_sub(1);
            }
        });
        if reached.is_none() {
            // (`obj`'s slot was used again since it died: its list is another object's and holds no entry of this binding (the binding's slot was not
            // freed, so no other binding could have taken it), so only the port's side is left to end)
            cells.with_q_of(port, &mut |q| {
                if let Some(f) = f.take() {
                    out = f(q);
                }
            });
        }
        out
    }

    /// The binding of `obj`, as (port, slot), after `after` in the list's order (the first one when `after` is `None`): a walk that survives the removal of
    /// the bindings it has passed. One take of `obj`'s lock per step (cold paths: a cascade copies the list in one take).
    pub fn bound_next(&self, obj: ObjId, after: Option<(ObjId, u32)>) -> Option<(ObjId, u32)> {
        use core::ops::Bound;
        with_binds_in(&*self.cells, obj, |s| {
            let b = s.binds.as_ref()?;
            match after {
                None => b.first_key_value().map(|(k, _)| *k),
                Some(a) => b
                    .range((Bound::Excluded(a), Bound::Unbounded))
                    .next()
                    .map(|(k, _)| *k),
            }
        })
        .flatten()
    }

    /// A binding was added with no room made for it (a defect the audit names).
    pub(crate) fn note_short_bind(&self) {
        self.short_binds.fetch_add(1, Relaxed);
    }

    /// The job object `id` is charged to, if it is live and charged.
    pub fn job_of(&self, id: ObjId) -> Option<JobId> {
        with_slot_in(&*self.cells, id, |s| s.job).flatten()
    }
}

pub struct Registry<T: Object> {
    pub(crate) cells: alloc::sync::Arc<dyn SlotCells<T>>,
    /// What a call reaches with no `&mut Registry` (OSP4 phase 2): the cells again, the meter, the garbage events, the sweep's phase and epoch.
    pub(crate) shared: alloc::sync::Arc<Shared<T>>,
    /// Vacant slots the full path took ahead of its creations (OSP5): `reserve_for` keeps at least one for every promised object and for the objects
    /// the call is about to make, so `create_charged` takes no slot from the store's pool, which may have to grow (an allocation). Free slots of the
    /// store's are its own ([`SlotCells::take_free`]); these are the registry's until it places objects in them.
    stash: ChunkVec<u32>,
    /// `needs_sweep` once `live` passes this.
    threshold: usize,
    /// The job ledger a destroyed charged object's credit goes to at once (LGS3, OD342: no credit is owed): bound by the kernel when it makes its state,
    /// and by a host world's first charged creation (`Registry::bind_ledger`). A handle of the ledger, which takes no lock for a credit.
    ledger: Option<crate::job::Jobs>,
    /// Where a destruction's credit is made (`bind_ledger_bracket`): the kernel's runs it inside the job ledger's gate, so the frame ledger's audit
    /// never reads a credit half made (a dead job's stock drained, its chain not yet credited); `None`, as the host worlds have it: in place.
    bracket: Option<fn(&mut dyn FnMut())>,
    /// The list of destructions the section that runs now has begun and not finished (ORG1: **the call's own**, not the registry's: the owner of the
    /// section installs its call's list when the section opens and takes it out when it ends, [`Registry::install_dying`]; between sections the registry
    /// holds none, so no call pays what another began. A host world, one thread of control, leaves its list here). Guarded by `OBJ0` like the section.
    dying: crate::dying::Dying,
    /// Marked objects whose references have not been followed yet (the worklist of the marking phase).
    mark_work: ChunkVec<ObjId>,
    /// Where the freeing phase is up to in the slot table.
    cursor: usize,
    /// Where the marker's search for grey slots is up to (`next_grey`).
    grey_cursor: usize,
    /// The live objects that have a `track_key` (T308), ordered by key: added when made (room made by `reserve_tracked`), removed when destroyed.
    tracked: crate::fmap::FMap<(u64, ObjId), ()>,
    /// Scratch for the references of the object being scanned (kept between calls: a slice allocates only when an object holds more than before).
    scan: ChunkVec<ObjId>,
    /// Objects the current sweep has freed so far.
    swept: usize,
    /// The roots of the running sweep are still being shaded by the caller, a slice at a time (`sweep_begin_pending`): nothing is freed until it says done.
    roots_pending: bool,
    /// A reference of a live object could not be followed for lack of memory (T177): the running sweep must free nothing.
    mark_incomplete: bool,
    /// The timers' queues (OF1; OSP4: one per hart, each under its `TIMERQ`, shared with the kernel's tick) and the CPU list (OF2, under `OBJ0` with the
    /// registry). A timer's own state is in its object.
    pub timers: crate::timer::TimerSet,
    /// KSC6: a pass is asked for (by a threshold, a teardown or a creation short of room) and none has begun since; cleared when a pass begins, in the section that
    /// began it, so a request made before a pass begins is covered by it and one made after is not.
    wanted: bool,
    /// `events` when the running or last pass began.
    began_at: u64,
    /// SFU7: a refusal or CRITICAL memory asked for the collector to be lifted, and no pass that began after the request has ended (cleared by `pass_ended` and the
    /// unfinished ends when no new request stands): the lift lasts until the pass the request asked for is done, not for one unit of it.
    lift_for: bool,
    /// SFU7: the last pass that ended freed nothing (or ended unfinished): a lift is not asked for again until one frees something, so a program that refuses itself
    /// over and over cannot hold the collector above the ordinary threads (the asks stand; they run the pass at its own priority).
    unproductive: bool,
    /// `began_at` of the last pass that ended (cleanly or not): a creation short of room that saw `events` = n is covered once this is n or more.
    ended_at: u64,
    /// The objects the last pass that ended freed (0 for one that ended unfinished, T177).
    last_freed: usize,
    /// The passes that ended unfinished (T177: for want of memory), counted; a waiting creation is answered when one ends (KSC6).
    unfinished: u64,
    /// KSC6: the last creating call was refused for want of room that garbage may hold (the registry's cap, the job's objects or kernel bytes), as opposed to a
    /// full handle table: set where the refusal is made (which holds the registry by `&`), read and cleared by the kernel after the call.
    short: core::sync::atomic::AtomicBool,
    /// KSC6: the `sweep_step` calls that did work, since the registry was made (the tests bound a pass's slices and a creator's help by it).
    slices: u64,
    /// Negative control (`fault-collect-restart`): the graph changed since the pass began, so the pass starts over.
    #[cfg(feature = "fault-collect-restart")]
    restart_due: bool,
}

/// The kinds of peer-close watch (KSC4, `Object::close_watch`): a pager's request channel (the kernel's end, tagged with the pager), and a job's exception channel
/// (tagged with the job). One counter each (`Shared::dead_peers_take`, ORG1), so that a reaper takes only its own.
pub const CLOSE_KINDS: usize = 2;
pub const CLOSE_PAGER: usize = 0;
pub const CLOSE_JOB_EXC: usize = 1;

/// The phases of an incremental sweep (MM10, KERNEL-V1-SPEC 4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle = 0,
    Marking = 1,
    Freeing = 2,
    /// The in-flight collector's pass (OSP6, `collect::Pass`): the barrier makes a candidate live ([`CAND`]), the whole-graph sweep's marks are not used.
    Inflight = 3,
}

/// The observer records a registry's table starts with (the host tests' registries; the kernel sizes its own at boot, `Registry::set_obs_capacity`).
const OBS_RECS_FIRST: usize = 64;

/// The mark bit of a **grey** object (OSP4 phase 2): shaded through [`Shared::shade`] with no `&mut Registry`, its references not followed yet. A slot's
/// mark is `epoch` (black: reached, and followed or about to be from the marker's own list), `epoch | GREY` (grey: reached, waiting for the marker to find
/// it), or anything else (white). The marking phase does not end while any slot is grey ([`Shared::greys`]): the marker scans the cells for them a slice
/// at a time, blackens each with a swap and follows its references. The freeing phase frees only white slots, so a grey or black object is never freed.
pub const GREY: u64 = 1 << 63;

/// The mark bit of an in-flight collector's **candidate** (OSP6, OD324): during the pass of epoch `e`, a slot's mark is `e | CAND` while the pass may
/// free it (every counted reference it had at the gather was in a queued message), `e` once it is live for this pass (the barrier, [`Shared::shade`],
/// or the pass's own flood made it so, or it was made during the pass), anything else when the pass has not looked at it. A candidate becomes live
/// only by a compare-and-swap, so exactly one party (the barrier or the pass) pushes it on the stack of objects whose references are followed.
pub const CAND: u64 = 1 << 62;

/// The part of a registry a call reaches with a shared reference (OSP4 phase 2, SCHED-SMP-SPEC amendment of 2026-12-04 (b)): the cells (each slot under
/// its own lock), and the counters a hot call moves, as atomics: the IPC meter and its cap (PL8), the garbage-making events (KSC6), the port units (OF3)
/// and the sweep's phase and epoch, with the count of grey slots, so the write barrier ([`Shared::shade`]) needs no `&mut Registry`.
///
/// **In-flight handles (SW1).** A handle moved out of a queued message into a table is taken out under the channel's lock and inserted under the reader's
/// `HT` after it; between the two it is in neither place. The take-out shades it (grey) before the channel's lock is let go, so while a sweep runs the
/// marker cannot miss it: a grey object is never freed, and a pass does not leave marking while a grey slot remains. A take-out made before the pass
/// began needs no shade: the pass's roots are shaded from the tables after it began, and the kernel runs the take-out and the insert in one
/// section with respect to the start of a pass (today: under `OBJ0`; with no `OBJ0`, inside an epoch pin that the pass's start waits out).
pub struct Shared<T: Object> {
    cells: alloc::sync::Arc<dyn SlotCells<T>>,
    /// Sum of `meter()` over live objects (kept as data is queued and dequeued, and by destruction).
    meter: AtomicUsize,
    /// The most bytes that may be queued in all channels and sockets (PL8).
    ipc_cap: AtomicUsize,
    /// KSC6: the events that can make garbage, since boot: a reference dropped while its object lives on (a holder going), and a handle moved into a message
    /// (`note_transfer`). Garbage is made only by one of them (the last outside reference to a cycle going or going into a queue), so a pass that began after
    /// the n-th has seen all the garbage the first n made.
    events: AtomicU64,
    /// Entries the port notes and the polls looked at, since the registry was made (OF3: the cost of keeping the ready lists, as units the host tests hold to a
    /// bound: a touch costs one unit per binding of the touched object, a poll one per packet taken).
    port_units: AtomicU64,
    /// Where a sweep is (MM10): `Idle`, marking reachable objects in slices, or freeing the unmarked ones in slices (a `Phase` as `u8`).
    phase: AtomicU8,
    /// The number of the current (or last) sweep: an object whose mark is it (or it with [`GREY`]) is reachable.
    epoch: AtomicU64,
    /// Slots whose mark is grey (each swap to grey adds one, each swap from grey takes one).
    greys: AtomicUsize,
    /// The observer records, one per admitted thread (`kcore::obsrec`): reached under the lock of the object whose list a record is on.
    pub(crate) recs: crate::obsrec::RecArena,
    /// The observers' counts (`kcore::observe::ObsCounters`, OSP4 part 3).
    obs: crate::observe::ObsCounters,
    /// Is a ledger bound to the registry (`Registry::bind_ledger`, LGS3)? A hot creation of a charged object needs one (its destruction credits it at
    /// once); before, the full path binds it (`ipc::Full::Unbound`).
    bound: AtomicBool,
    /// The live objects (OSP5: an atomic, moved by the full path under `OBJ0` and by lock-free creations, [`Shared::create`], and destructions,
    /// [`Shared::release_slot`]).
    live: AtomicUsize,
    /// Objects whose room was promised (`Registry::promise`, T257: a thread's exception, OD155 (4)) and that are not made yet: every `reserve_for`
    /// keeps room for them too, and they count against `cap`, so a promised object is made later with nothing allocated (`create_promised`).
    /// Changed only by the full path.
    promised: AtomicUsize,
    /// The most objects that may be live (the backstop, PL8: the default is `abi::limits::MAX_OBJECTS`; the kernel sets it from RAM at boot).
    cap: AtomicUsize,
    /// The koid the next object gets (a counter from 1, CNT1; test builds start it high, `Registry::fast_forward_koid`).
    next_koid: AtomicU64,
    /// KT9 for the lock-free creations (OSP5): the objects every list a pass pushes to has room for (ORG1: the registry's `mark_work` alone: a destruction
    /// pushes nowhere that needs room, its call's dying list is linked through the slots), stored by the full path where it grows it (`Registry::reserve_tables`,
    /// `prealloc`). [`Shared::create`] admits only below it less the promised objects and [`CREATE_SLACK`], as below the cap. ORG3 removes it with `mark_work`.
    list_room: AtomicUsize,
    /// ORG1 (KSC4): the watched objects whose peer was destroyed, per kind of watch, since the owner's reaper last took the count: a destruction that tells a
    /// watched survivor adds one (after the survivor's word is stored); the reaper swaps it to 0 and, if it was not, looks at the objects it keeps
    /// (`Object::close_watch`; a death that comes during the look adds one again, so the next look finds it).
    dead_peers: [crate::sync::AtomicU64; CLOSE_KINDS],
    /// ORG1 (K6): adds to an object's bindings that found no room made (a defect: `bound_reserve` comes first). A statistic.
    short_binds: core::sync::atomic::AtomicU32,
    /// ORG1 (K9): the slices of owed references paid since boot (`Dying::pay` over a non-empty list), a statistic (`debug_stat` 333).
    slices_paid: AtomicU64,
    /// ORG1 (the leak oracle, `debug_stat` 326): the references the destructions begun put on dying lists (`pushed`) and those paid, and the shells begun and
    /// ended. A shell is a destroyed body that stays in its slot until its references are paid (and its cleanup is handed out): it is out of `live`, the meter and
    /// the ledger, so only these counters see one that was never paid. Relaxed words, one add per destruction (as `live`'s), read as a difference.
    dy: [AtomicU64; 4],
    /// The collector's threshold trigger as the full path last left it (`Registry::threshold`, mirrored, OSP5): a lock-free creation that would carry
    /// the live count past it, or past the overdue mark, goes to the full path, which asks for the pass ([`Shared::trigger_due`]).
    hint_threshold: AtomicUsize,
    /// `Registry::wanted`, mirrored (a pass is asked for and not begun: the threshold trigger would ask nothing more).
    hint_wanted: AtomicBool,
    /// The generation a slot never used before starts at (0; test builds start it near the limit, `Registry::set_first_generation`).
    first_gen: AtomicU64,
    /// OSP6: the objects with a reference in a queued message (each cell's `infl` count above zero: moved on the count's rises from and falls to zero,
    /// and by a destruction that finds one), what the collector's trigger compares with its threshold.
    inflight: crate::sync::AtomicUsize,
    /// OSP6: the head of the list of cells whose in-flight count rose from zero while on no list (pushed by any writer, a lock-free stack through
    /// `Aux::ilink`; the collector takes the whole list at a pass's start).
    ihead: crate::sync::AtomicU32,
    /// OSP6: the head of the stack of candidates made live during a pass (through `Aux::glink`): pushed by the barrier and by the pass, taken whole by the pass.
    ghead: crate::sync::AtomicU32,
    /// OSP6: barriers between their look at a candidate's mark and the push of what they made live (the pass decides nothing while one is under way).
    pending: crate::sync::AtomicUsize,
    /// Negative control (`fault-collect-restart`): the graph changed since the pass began (a note made with no `&mut Registry`), so the pass starts over.
    #[cfg(feature = "fault-collect-restart")]
    restart_due: core::sync::atomic::AtomicBool,
}

/// How far short of the object cap and of the koids' end a lock-free creation ([`Shared::create`]) stops (OSP5): at least the most objects one
/// call of the full path admits at once (`Registry::admit(n)` and `reserve_for(n)`: one or two, a channel's or a socket's pair), so an admission of
/// the full path, made under `OBJ0` while lock-free creations run, still holds when its objects are made.
#[cfg(not(feature = "fault-hot-admit-no-slack"))]
pub const CREATE_SLACK: usize = 64;
/// Negative control (`fault-hot-admit-no-slack`, `hot_create_concurrency`'s full-path model must fail with it): no room kept for the full path's
/// admissions, so a lock-free creation between a full-path admission (or promise) and its creation carries `live + promised` past the cap.
#[cfg(feature = "fault-hot-admit-no-slack")]
pub const CREATE_SLACK: usize = 0;

/// The room the full path keeps in the destruction lists over the objects it admits (`Registry::reserve_tables`, OSP5): twice [`CREATE_SLACK`], so
/// `list_room - promised - CREATE_SLACK` leaves the lock-free creations at least `CREATE_SLACK` objects of room after each growth.
const LIST_SLACK: usize = CREATE_SLACK * 2;

/// `a` moved to `f(old)` in one atomic step (a compare-and-swap loop, `SeqCst`): `Ok(old)`, or `Err(old)` and nothing changed when `f` refuses.
fn update_usize(a: &AtomicUsize, f: impl Fn(usize) -> Option<usize>) -> Result<usize, usize> {
    let mut old = a.load(SeqCst);
    loop {
        let new = f(old).ok_or(old)?;
        match a.compare_exchange_weak(old, new, SeqCst, SeqCst) {
            Ok(_) => return Ok(old),
            Err(now) => old = now,
        }
    }
}

/// [`update_usize`] for a `u64`.
fn update_u64(a: &AtomicU64, f: impl Fn(u64) -> Option<u64>) -> Result<u64, u64> {
    let mut old = a.load(SeqCst);
    loop {
        let new = f(old).ok_or(old)?;
        match a.compare_exchange_weak(old, new, SeqCst, SeqCst) {
            Ok(_) => return Ok(old),
            Err(now) => old = now,
        }
    }
}

impl<T: Object> Shared<T> {
    fn new(cells: alloc::sync::Arc<dyn SlotCells<T>>) -> Shared<T> {
        Shared {
            cells,
            meter: AtomicUsize::new(0),
            ipc_cap: AtomicUsize::new(abi::limits::MAX_IPC_BYTES),
            events: AtomicU64::new(0),
            port_units: AtomicU64::new(0),
            phase: AtomicU8::new(Phase::Idle as u8),
            epoch: AtomicU64::new(0),
            greys: AtomicUsize::new(0),
            recs: crate::obsrec::RecArena::new(OBS_RECS_FIRST),
            obs: crate::observe::ObsCounters::default(),
            bound: AtomicBool::new(false),
            live: AtomicUsize::new(0),
            promised: AtomicUsize::new(0),
            cap: AtomicUsize::new(abi::limits::MAX_OBJECTS),
            next_koid: AtomicU64::new(1),
            list_room: AtomicUsize::new(0),
            dead_peers: [
                crate::sync::AtomicU64::new(0),
                crate::sync::AtomicU64::new(0),
            ],
            short_binds: core::sync::atomic::AtomicU32::new(0),
            slices_paid: AtomicU64::new(0),
            dy: [const { AtomicU64::new(0) }; 4],
            hint_threshold: AtomicUsize::new(SWEEP_MIN),
            hint_wanted: AtomicBool::new(false),
            first_gen: AtomicU64::new(0),
            inflight: crate::sync::AtomicUsize::new(0),
            ihead: crate::sync::AtomicU32::new(NIL),
            ghead: crate::sync::AtomicU32::new(NIL),
            pending: crate::sync::AtomicUsize::new(0),
            #[cfg(feature = "fault-collect-restart")]
            restart_due: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The peer-death counters, copied (a frame of its own, as `copy_dy`).
    #[inline(never)]
    fn copy_dead_peers(&self) -> [crate::sync::AtomicU64; CLOSE_KINDS] {
        let mut peers = self.dead_peers.iter();
        core::array::from_fn(|_| {
            crate::sync::AtomicU64::new(peers.next().map_or(0, |p| p.load(SeqCst)))
        })
    }

    /// The oracle's counters, copied (a frame of its own: `with_recs` builds the whole shared part on its stack).
    #[inline(never)]
    fn copy_dy(&self) -> [AtomicU64; 4] {
        let mut out = [const { AtomicU64::new(0) }; 4];
        for (o, i) in out.iter_mut().zip(&self.dy) {
            *o.get_mut() = i.load(Relaxed);
        }
        out
    }

    /// The same, with a table of `cap` observer records holding this one's (growth of the table, while the registry is its only owner).
    fn with_recs(&self, cap: usize) -> Shared<T> {
        Shared {
            cells: self.cells.clone(),
            meter: AtomicUsize::new(self.meter()),
            ipc_cap: AtomicUsize::new(self.ipc_cap()),
            events: AtomicU64::new(self.events()),
            port_units: AtomicU64::new(self.port_units()),
            phase: AtomicU8::new(self.phase.load(SeqCst)),
            epoch: AtomicU64::new(self.epoch()),
            greys: AtomicUsize::new(self.greys()),
            recs: self.recs.grown(cap),
            obs: self.obs.copy(),
            bound: AtomicBool::new(self.bound.load(SeqCst)),
            live: AtomicUsize::new(self.live()),
            promised: AtomicUsize::new(self.promised.load(SeqCst)),
            cap: AtomicUsize::new(self.cap.load(SeqCst)),
            next_koid: AtomicU64::new(self.next_koid.load(SeqCst)),
            list_room: AtomicUsize::new(self.list_room.load(SeqCst)),
            dead_peers: self.copy_dead_peers(),
            short_binds: core::sync::atomic::AtomicU32::new(self.short_binds.load(Relaxed)),
            slices_paid: AtomicU64::new(self.slices_paid.load(Relaxed)),
            dy: self.copy_dy(),
            hint_threshold: AtomicUsize::new(self.hint_threshold.load(SeqCst)),
            hint_wanted: AtomicBool::new(self.hint_wanted.load(SeqCst)),
            first_gen: AtomicU64::new(self.first_gen.load(SeqCst)),
            inflight: crate::sync::AtomicUsize::new(self.inflight.load(SeqCst)),
            ihead: crate::sync::AtomicU32::new(self.ihead.load(SeqCst)),
            ghead: crate::sync::AtomicU32::new(self.ghead.load(SeqCst)),
            pending: crate::sync::AtomicUsize::new(self.pending.load(SeqCst)),
            #[cfg(feature = "fault-collect-restart")]
            restart_due: core::sync::atomic::AtomicBool::new(self.restart_due.load(SeqCst)),
        }
    }

    /// The live objects.
    pub fn live(&self) -> usize {
        self.live.load(SeqCst)
    }

    /// A promise given back or used (the full path's, under `OBJ0`).
    fn unpromise(&self) {
        let _ = update_usize(&self.promised, |p| Some(p.saturating_sub(1)));
    }

    /// Make `obj` with one reference (the caller's), charged to `job` by the caller, with only `&Shared`, from any hart, beside other creations and
    /// the full path (OSP5). `Err` and nothing changed when the full path must decide (it is exact under `OBJ0`): the live objects within
    /// [`CREATE_SLACK`] of the cap (or of the lists' room, KT9: `list_room`) less the promised ones, or the koids within it of their end less the
    /// promised ones (both NO_MEMORY), or no slot (the store could not grow: NO_MEMORY).
    ///
    /// Why the full path stays exact: this admits only while `live + 1 <= min(cap, list_room) - promised - CREATE_SLACK` (a compare-and-swap of
    /// `live`, so two creations cannot both pass on one look), and takes a koid only while `koid + 1 + promised + CREATE_SLACK <= u64::MAX`. So these
    /// creations never carry `live` past `cap - promised - CREATE_SLACK`, nor the koid counter past `u64::MAX - promised - CREATE_SLACK`. The full
    /// path admits `n` (at most the slack) under `OBJ0` against the counts it reads, and lock-free creations made after its look and before its
    /// creation end at or below those marks, so its `n` objects still fit under the cap and the koids' end; a promise it adds (one at a time, under
    /// `OBJ0`) only lowers the marks, and its own admission counted the promise. The lists' room is the same argument: the full path reserves them for
    /// `live + promised + n` plus twice the slack (`Registry::reserve_tables`), so its `n` objects and the lock-free ones made meanwhile fit.
    ///
    /// Not for an object with a `track_key` (the registry lists those under `OBJ0`): debug-asserted.
    pub fn create(&self, obj: T, job: Option<JobId>) -> Result<ObjId, abi::status::Status> {
        if !self.admit_live(1) {
            return Err(abi::status::Status::NoMemory);
        }
        let Some(index) = self.cells.take_free() else {
            self.unadmit(1);
            return Err(abi::status::Status::NoMemory);
        };
        let Some(koid) = self.take_koids(1) else {
            // (the slot was never published: no reader can hold it, so it goes straight back)
            self.cells.give_free(index);
            self.unadmit(1);
            return Err(abi::status::Status::NoMemory);
        };
        Ok(self.place_new(index, obj, job, koid))
    }

    /// The admission of `n` lock-free creations (OSP5, [`Shared::create`]): `live` moved up by `n` in one compare-and-swap if it stays at or below
    /// `min(cap, list_room) - promised - CREATE_SLACK`. False, and nothing changed, otherwise.
    ///
    /// The limit is read again at every attempt of the compare-and-swap (inside its closure), so a promise, a cap or a growth of the lists made
    /// before an attempt is seen by it. One made between an attempt's reads and its swap is not (the swap covers `live` alone): that is one
    /// promise at most (the full path promises one at a time, under `OBJ0`) or a cap or room that moved by the full path's own admission, both
    /// within [`CREATE_SLACK`], which is the room kept for exactly this window.
    pub(crate) fn admit_live(&self, n: usize) -> bool {
        update_usize(&self.live, |l| {
            let limit = self
                .cap
                .load(SeqCst)
                .min(self.list_room.load(SeqCst))
                .saturating_sub(self.promised.load(SeqCst))
                .saturating_sub(CREATE_SLACK);
            l.checked_add(n).filter(|&t| t <= limit)
        })
        .is_ok()
    }

    /// An admission ([`Shared::admit_live`]) given back: no object was made.
    pub(crate) fn unadmit(&self, n: usize) {
        let _ = update_usize(&self.live, |l| Some(l.saturating_sub(n)));
    }

    /// `n` koids for lock-free creations, the first of them (OSP5, CNT1): `None`, and nothing taken, within [`CREATE_SLACK`] and the promised objects of
    /// the koids' end.
    pub(crate) fn take_koids(&self, n: usize) -> Option<u64> {
        // (the limit read again at every attempt, as `admit_live` does)
        update_u64(&self.next_koid, |k| {
            let koid_limit = u64::MAX
                .saturating_sub(self.promised.load(SeqCst) as u64)
                .saturating_sub(CREATE_SLACK as u64);
            k.checked_add(n as u64).filter(|&t| t <= koid_limit)
        })
        .ok()
    }

    /// An admitted lock-free creation placed (the caller passed [`Shared::admit_live`] and took the koid): `obj` in the vacant slot `index`, live.
    pub(crate) fn place_new(&self, index: u32, obj: T, job: Option<JobId>, koid: u64) -> ObjId {
        debug_assert!(
            obj.track_key().is_none(),
            "an object with a track key is made on the full path"
        );
        self.place(index, obj, job, koid)
    }

    /// Would `n` more objects fire one of the collector's creating triggers (KSC6: the threshold, with no pass running and none asked for; or the
    /// overdue mark, half as much again, which lifts the collector)? A lock-free creation then goes to the full path, which asks (OSP5). Read from
    /// the full path's last values (`hint_threshold`, `hint_wanted`), with no lock: a creation that races a change of them is one that either path
    /// could have made first.
    ///
    /// OSP6: the trigger counts the objects in flight (`inflight_due`), which a creation does not move, so this is false; the negative control
    /// `fault-collect-live-trigger` keeps KSC6's count of the live objects.
    pub fn trigger_due(&self, n: usize) -> bool {
        if !LIVE_TRIGGER {
            return false;
        }
        self.due(self.live().saturating_add(n))
    }

    /// Would `n` more objects in flight fire the collector's trigger (OSP6: the threshold, with no pass running and none asked for, or the overdue
    /// mark)? A hot write that queues handles then goes to the full path, which asks (`ipc::enqueue_staged`). False under KSC6's live trigger.
    pub fn inflight_due(&self, n: usize) -> bool {
        if LIVE_TRIGGER {
            return false;
        }
        self.due(self.inflight().saturating_add(n))
    }

    fn due(&self, count: usize) -> bool {
        let th = self.hint_threshold.load(SeqCst);
        (self.phase() == Phase::Idle && !self.hint_wanted.load(SeqCst) && count > th)
            || count > th.saturating_add(th / 2)
    }

    /// The objects with a reference in a queued message (OSP6).
    pub fn inflight(&self) -> usize {
        self.inflight.load(SeqCst)
    }

    /// Object `id`'s references in queued messages (OSP6; 0 for a slot not made).
    pub fn infl(&self, id: ObjId) -> u32 {
        aux_do(&*self.cells, id.index, |a| a.infl.load(SeqCst) & INFL_COUNT).unwrap_or(0)
    }

    /// One more reference of live object `id` is in a queued message (OSP6, IF1): made in the step that puts the entry in the queue, under the
    /// queue's lock (`ipc::put_message`, the exception's put, a failed read's entries put back), and before the entry is shaded. A count that rises
    /// from zero counts the object in flight and, if the cell is on no list of the collector's, pushes it on the shared one.
    pub fn infl_in(&self, id: ObjId) {
        let Some((first, list)) = aux_do(&*self.cells, id.index, |a| {
            let old = a.infl.fetch_add(1, SeqCst);
            let list = old & LISTED == 0 && a.infl.fetch_or(LISTED, SeqCst) & LISTED == 0;
            (old & INFL_COUNT == 0, list)
        }) else {
            return;
        };
        if first {
            self.inflight.fetch_add(1, SeqCst);
        }
        if list {
            self.push_link(&self.ihead, id.index, Link::Infl);
        }
    }

    /// One reference of live object `id` left a queued message (OSP6, IF1): in the step that takes the entry out (a read's take-out, under the
    /// channel's lock, **before** its shade: count first, then barrier), or that destroys the message's channel (the reference is then the release
    /// list's). Never below zero. A reference to an object no longer there changes nothing: an MM10 sweep that dooms one member of a cycle first
    /// pays the references it held, and the member they free is destroyed holding a reference to the doomed one, whose count went with it.
    /// (Checked by generation: an object `id` names that is there is held by the reference that leaves, so it cannot go meanwhile.)
    pub fn infl_out(&self, id: ObjId) {
        if self.cells.published(id.index) != Some(id.gen) {
            return;
        }
        let last = aux_do(&*self.cells, id.index, |a| {
            let mut v = a.infl.load(SeqCst);
            loop {
                if v & INFL_COUNT == 0 {
                    debug_assert!(false, "an in-flight count went below zero");
                    return false;
                }
                // (the count's bits are not zero, so this takes one from them and leaves `LISTED` as it was)
                match a
                    .infl
                    .compare_exchange(v, v.wrapping_sub(1), SeqCst, SeqCst)
                {
                    Ok(_) => return v & INFL_COUNT == 1,
                    Err(now) => v = now,
                }
            }
        });
        if last == Some(true) {
            self.inflight.fetch_sub(1, SeqCst);
        }
    }

    /// Slot `i`'s object is destroyed: its in-flight count goes to zero (the cell stays on whatever list it is on).
    pub(crate) fn infl_reset(&self, i: u32) {
        if aux_do(&*self.cells, i, |a| {
            a.infl.fetch_and(LISTED, SeqCst) & INFL_COUNT != 0
        }) == Some(true)
        {
            self.inflight.fetch_sub(1, SeqCst);
        }
    }

    /// Push cell `i` on the lock-free stack `head` through its link `which` (the caller alone may push it: it set `LISTED`, or won the mark's
    /// compare-and-swap).
    pub(crate) fn push_link(&self, head: &crate::sync::AtomicU32, i: u32, which: Link) {
        let mut h = head.load(SeqCst);
        loop {
            aux_do(&*self.cells, i, |a| which.of(a).store(h, SeqCst));
            match head.compare_exchange(h, i, SeqCst, SeqCst) {
                Ok(_) => return,
                Err(now) => h = now,
            }
        }
    }

    /// The shared list of cells to look at (OSP6), taken whole: its head (`NIL` for none).
    pub(crate) fn take_listed(&self) -> u32 {
        self.ihead.swap(NIL, SeqCst)
    }

    /// The stack of candidates made live, taken whole: its head.
    pub(crate) fn take_greys(&self) -> u32 {
        self.ghead.swap(NIL, SeqCst)
    }

    /// Is a barrier between its look at a candidate and its push, or something on the stack? (The pass's decision waits until neither.)
    pub(crate) fn barriers_quiet(&self) -> bool {
        self.pending.load(SeqCst) == 0 && self.ghead.load(SeqCst) == NIL
    }

    /// The next cell after `i` through `which` (`NIL` for none).
    pub(crate) fn link(&self, i: u32, which: Link) -> u32 {
        aux_do(&*self.cells, i, |a| which.of(a).load(SeqCst)).unwrap_or(NIL)
    }

    /// Set cell `i`'s link `which` (the list's owner only).
    pub(crate) fn set_link(&self, i: u32, which: Link, to: u32) {
        aux_do(&*self.cells, i, |a| which.of(a).store(to, SeqCst));
    }

    /// The in-flight barrier (OSP6, OD324): `id` gets a reference outside the queues while a pass may hold it a candidate. A candidate is made live
    /// (one compare-and-swap) and pushed on the stack the pass follows; any other object not yet looked at is made live for this pass (it is not made a
    /// candidate after). Counted in `pending` from before the swap to after the push, so the pass cannot decide between the two.
    fn shade_inflight(&self, id: ObjId) {
        loop {
            if self.phase() != Phase::Inflight {
                return;
            }
            let epoch = self.epoch();
            if self.cells.published(id.index) != Some(id.gen) {
                return;
            }
            let m = self.cells.mark(id.index);
            if m == epoch {
                return;
            }
            if m == epoch | CAND {
                self.pending.fetch_add(1, SeqCst);
                if self.cells.cas_mark(id.index, m, epoch) {
                    // (a pass that ended since this look is not pushed for: the next one's `inflight_begin` waited for barriers counted before its
                    // look at `pending` and drops the stack; this one, counted after it, sees the new epoch here and looks again)
                    if self.epoch() != epoch {
                        self.pending.fetch_sub(1, SeqCst);
                        continue;
                    }
                    self.push_link(&self.ghead, id.index, Link::Grey);
                    self.pending.fetch_sub(1, SeqCst);
                    return;
                }
                self.pending.fetch_sub(1, SeqCst);
                continue;
            }
            // (a mark of a later pass than the epoch read: this look is stale, made before that pass began; look again)
            // (a whole sweep's grey bit, left by a barrier that raced its end, is no pass's: the mark is one not looked at)
            if m & !(CAND | GREY) > epoch {
                continue;
            }
            if self.cells.cas_mark(id.index, m, epoch) {
                self.mark_replaced(m);
                if self.epoch() != epoch {
                    continue;
                }
                return;
            }
        }
    }

    /// The koid of live object `id` (`Registry::koid` with only `&Shared`: the concurrency models read it as the creator sees it).
    pub fn koid_of(&self, id: ObjId) -> Option<u64> {
        with_slot_in(&*self.cells, id, |s| s.koid)
    }

    /// The lists' room for objects (`list_room`, KT9).
    pub fn list_room(&self) -> usize {
        self.list_room.load(SeqCst)
    }

    /// KSC6 with no `&mut Registry`: a reference went and its object lives on (a hot close of one handle of several).
    pub fn note_drop(&self) {
        self.note_event();
        #[cfg(feature = "fault-collect-restart")]
        self.restart_due.store(true, SeqCst);
    }

    /// Open the state a new port keeps under its second lock, stamped as `id`'s (`Registry::q_open` with only `&Shared`, OSP5): false when `id` is not
    /// live.
    pub fn q_open(&self, id: ObjId, q: T::Q) -> bool {
        if self.cells.published(id.index) != Some(id.gen) {
            return false;
        }
        let mut q = Some(q);
        self.cells.with_qcell(id.index, &mut |c| {
            if let Some(q) = q.take() {
                c.open(id.gen, q);
            }
        });
        q.is_none()
    }

    /// Put `obj` in the vacant slot `index` (taken from the store, the caller's alone) with one reference, koid `koid` and charged to `job`, and
    /// publish it live: what every creation does, the full path's (`Registry::create_charged`) and the lock-free one's. A slot never used before
    /// (koid 0) starts at the registry's first generation; a reused one keeps the generation its last destruction moved it to.
    fn place(&self, index: u32, obj: T, job: Option<JobId>, koid: u64) -> ObjId {
        // (an object made while a sweep runs is reachable by definition: the sweep must not free it)
        let born_mark = if self.phase() == Phase::Idle {
            0
        } else {
            self.epoch()
        };
        let first_gen = self.first_gen.load(SeqCst);
        let mut obj = Some(obj);
        let cells = &*self.cells;
        let mut old_mark = 0;
        let gen = at_in(cells, index, |slot| {
            if slot.koid == 0 {
                slot.gen = first_gen;
            }
            // (the born mark under the slot's lock, before the object is there: a pass that doomed this slot's last object by its mark, under this
            // lock, finds either no object or this mark, never a stale candidate's mark on a new object. OSP6)
            old_mark = cells.swap_mark(index, born_mark);
            slot.refs = 1;
            slot.koid = koid;
            slot.obj = obj.take();
            slot.job = job;
            slot.watchers = 0;
            // (a new object in the slot starts with no bindings; the map's chunks stay for the next bind)
            if let Some(b) = slot.binds.as_mut() {
                b.clear();
            }
            slot.bind_reserved = 0;
            slot.sig = 0;
            slot.ol = crate::obsrec::ObsList::EMPTY;
            slot.gen
        })
        .unwrap_or(0);
        debug_assert!(obj.is_none(), "slot {index} was never made");
        if old_mark & GREY != 0 {
            self.greys.fetch_sub(1, SeqCst);
        }
        self.cells.publish(index, gen, true);
        let id = ObjId { index, gen };
        // (WOB1) a new object shows what its own state shows (a pair's ends are settled when they are linked)
        if self.obs.on() {
            let word = crate::observe::derived_word_in(&*self.cells, id).unwrap_or(0);
            with_slot_in(&*self.cells, id, |s| s.sig = word);
        }
        id
    }

    /// What a destruction does with the slot and the count once the object is out of the slot (its generation moved on and published not live), with
    /// only `&Shared` (OSP5): one object fewer live, and the slot retired through the store's epoch ([`SlotCells::retire_free`]), unless `retire` says
    /// its generation is exhausted (CNT1: a slot at `GEN_LAST` is never used again).
    pub fn release_slot(&self, index: u32, retire: bool) {
        self.live_dec();
        self.retire_slot(index, retire);
    }

    /// One object fewer live (ORG1: a destruction that keeps its body in the slot for its references or its cleanup is over for the count when it is begun,
    /// as a destroyed object's always was; the slot itself is given back when the body is, `retire_slot`).
    pub(crate) fn live_dec(&self) {
        let _ = update_usize(&self.live, |l| Some(l.saturating_sub(1)));
    }

    /// The slot of a finished destruction goes to the store's epoch retire, unless its generation is exhausted (CNT1).
    pub(crate) fn retire_slot(&self, index: u32, retire: bool) {
        if !retire {
            self.cells.retire_free(index);
        }
    }

    /// A watched survivor was told its peer is gone (ORG1, KSC4): one more death of `kind` for the owner's reaper. False for a kind there is none of.
    pub(crate) fn dead_peer_bump(&self, kind: usize) -> bool {
        match self.dead_peers.get(kind) {
            Some(c) => {
                c.fetch_add(1, Release);
                true
            }
            None => false,
        }
    }

    /// `dead_peer_bump`, for the tests that play a destruction's part (the host's checkers).
    pub fn dead_peer_bump_for_test(&self, kind: usize) -> bool {
        self.dead_peer_bump(kind)
    }

    /// The deaths of watched peers of `kind` since the last take, the count cleared (the owner's reaper: it looks at what it keeps only if this is not 0). A
    /// death that comes after the swap counts for the next take.
    pub fn dead_peers_take(&self, kind: usize) -> u64 {
        // (negative control `fault-dead-peers-store`: the count read and then cleared by a store, so a death between the two is lost)
        #[cfg(feature = "fault-dead-peers-store")]
        return self.dead_peers.get(kind).map_or(0, |c| {
            let v = c.load(Acquire);
            c.store(0, Release);
            v
        });
        #[cfg(not(feature = "fault-dead-peers-store"))]
        self.dead_peers.get(kind).map_or(0, |c| c.swap(0, Acquire))
    }

    /// The deaths of watched peers of `kind` not taken yet (a look, the tests').
    pub fn dead_peers_pending(&self, kind: usize) -> u64 {
        self.dead_peers.get(kind).map_or(0, |c| c.load(Acquire))
    }

    /// A slice of owed references is paid (K9, a statistic).
    pub(crate) fn note_slice(&self) {
        self.slices_paid.fetch_add(1, Relaxed);
    }

    /// The slices of owed references paid since boot, by whoever paid them (a statistic).
    pub fn slices_paid(&self) -> u64 {
        self.slices_paid.load(Relaxed)
    }

    /// A destruction began whose body stays in its slot holding `refs` references (`Dying::begin`): one shell, `refs` references owed.
    pub(crate) fn note_shell_begun(&self, refs: usize) {
        self.dy[2].fetch_add(1, Relaxed);
        self.dy[0].fetch_add(refs as u64, Relaxed);
    }

    /// `n` of the references on dying lists were released (`Dying::pay`).
    pub(crate) fn note_refs_paid(&self, n: usize) {
        self.dy[1].fetch_add(n as u64, Relaxed);
    }

    /// A shell ended: its body was dropped, or handed out for its owner's cleanup.
    pub(crate) fn note_shell_ended(&self) {
        self.dy[3].fetch_add(1, Relaxed);
    }

    /// The destructions begun and not yet paid, in any call's list: `(references owed, shells outstanding)`. Both are 0 when every list is empty; a shell or a
    /// reference that no list holds any more (a leak) leaves them above 0 for good, which no other count shows (the shell is out of `live` and the meter).
    /// Read without a lock: while destructions run it may be torn by one step, never at rest.
    pub fn dying_owed(&self) -> (u64, u64) {
        let paid = self.dy[1].load(Relaxed);
        let ended = self.dy[3].load(Relaxed);
        (
            // (wrapping: the paid and ended counts are read first, so a pushed count below them is a defect that shows as a huge number, not a hidden 0)
            self.dy[0].load(Relaxed).wrapping_sub(paid),
            self.dy[2].load(Relaxed).wrapping_sub(ended),
        )
    }

    /// Adds to an object's bindings that found no room made (a defect: `bound_reserve` comes first; a statistic).
    pub fn short_binds(&self) -> u32 {
        self.short_binds.load(Relaxed)
    }

    /// KSC6 with no `&mut Registry`: a handle went into a queue (`Barrier::note_transfer` of a view).
    pub fn note_transfer(&self) {
        self.note_event();
        #[cfg(feature = "fault-collect-restart")]
        self.restart_due.store(true, SeqCst);
    }

    /// A debug check of a message's handles as they go into a queue during a sweep: none is white (`Registry::debug_assert_not_white`).
    pub fn debug_assert_not_white(&self, id: ObjId) {
        debug_assert!(
            matches!(self.phase(), Phase::Idle | Phase::Inflight)
                || self.cells.published(id.index) != Some(id.gen)
                || self.reached(id.index, self.epoch()),
            "a white object is going into a queued message during a sweep"
        );
    }

    /// The observers' counts.
    pub fn obs_counters(&self) -> &crate::observe::ObsCounters {
        &self.obs
    }

    /// Is a ledger bound to the registry (LGS3: `Registry::bind_ledger`)?
    pub fn ledger_bound(&self) -> bool {
        self.bound.load(SeqCst)
    }

    /// The threads whose wakes found no room in a caller's answer (`kcore::observe::Answer::owed`): each flagged record's flag is taken and its
    /// thread given to `f`, after the caller's locks. O(records); only for a call whose answer overflowed.
    pub fn take_owed(&self, f: &mut dyn FnMut(crate::observe::Tid)) {
        if self.obs.owed() == 0 {
            return;
        }
        for i in 0..self.recs.capacity() {
            let i = i as u32;
            if self.recs.take_owed(i) {
                self.obs.take_owed_one();
                if let Some(t) = self.recs.thread(i) {
                    f(t);
                }
            }
        }
    }

    /// The observer records.
    pub fn recs(&self) -> &crate::obsrec::RecArena {
        &self.recs
    }

    /// The slots.
    pub fn cells(&self) -> &dyn SlotCells<T> {
        &*self.cells
    }

    /// Bytes currently counted by the meter.
    pub fn meter(&self) -> usize {
        self.meter.load(Relaxed)
    }

    /// The most bytes that may be queued in all channels and sockets together.
    pub fn ipc_cap(&self) -> usize {
        self.ipc_cap.load(Relaxed)
    }

    /// Add `n` bytes to the meter if they fit under the cap (the charge of a write, PL8): false, and nothing changed, when they do not.
    pub fn meter_try_add(&self, n: usize) -> bool {
        let cap = self.ipc_cap();
        let mut m = self.meter.load(Relaxed);
        loop {
            let Some(t) = m.checked_add(n).filter(|&t| t <= cap) else {
                return false;
            };
            match self.meter.compare_exchange_weak(m, t, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(now) => m = now,
            }
        }
    }

    /// Add as many of `want` bytes to the meter as fit under the cap, in one atomic step (a socket write takes what room there is, PL8): the bytes
    /// added, 0 when the meter is at the cap.
    pub fn meter_take_up_to(&self, want: usize) -> usize {
        let cap = self.ipc_cap();
        let mut m = self.meter.load(Relaxed);
        loop {
            let n = want.min(cap.saturating_sub(m));
            if n == 0 {
                return 0;
            }
            match self
                .meter
                .compare_exchange_weak(m, m.saturating_add(n), Relaxed, Relaxed)
            {
                Ok(_) => return n,
                Err(now) => m = now,
            }
        }
    }

    /// Take `n` bytes off the meter (never below zero).
    pub fn meter_sub(&self, n: usize) {
        let mut m = self.meter.load(Relaxed);
        while let Err(now) =
            self.meter
                .compare_exchange_weak(m, m.saturating_sub(n), Relaxed, Relaxed)
        {
            m = now;
        }
    }

    /// The garbage-making events so far (KSC6).
    pub fn events(&self) -> u64 {
        self.events.load(SeqCst)
    }

    /// Count a garbage-making event (KSC6): a reference dropped while its object lives on, a handle moved into a message.
    pub fn note_event(&self) {
        self.events.fetch_add(1, SeqCst);
    }

    /// The port units so far (OF3).
    pub fn port_units(&self) -> u64 {
        self.port_units.load(Relaxed)
    }

    /// Count `n` port units (OF3).
    pub fn port_units_add(&self, n: u64) {
        self.port_units.fetch_add(n, Relaxed);
    }

    /// The port units' counter (the observers' cascade adds to it with no `T`).
    pub(crate) fn port_units_cell(&self) -> &AtomicU64 {
        &self.port_units
    }

    fn phase(&self) -> Phase {
        match self.phase.load(SeqCst) {
            0 => Phase::Idle,
            1 => Phase::Marking,
            2 => Phase::Freeing,
            _ => Phase::Inflight,
        }
    }

    /// Is an in-flight collector's pass running (OSP6)?
    pub fn inflight_active(&self) -> bool {
        self.phase() == Phase::Inflight
    }

    fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, SeqCst);
    }

    /// The number of the current (or last) sweep.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(SeqCst)
    }

    /// Is a sweep running?
    pub fn sweep_active(&self) -> bool {
        self.phase() != Phase::Idle
    }

    /// The slots that are grey now (a sweep's marking is not over while there are any).
    pub fn greys(&self) -> usize {
        self.greys.load(SeqCst)
    }

    /// The write barrier with no `&mut Registry` (OSP4 phase 2): if a sweep runs and `id` is a live object not reached yet, make it grey; the marker finds
    /// it ([`GREY`]). Takes no lock; a no-op when no sweep runs or `id` is not live. Called under the lock of the object `id` was taken from (a message's
    /// channel, a table's `HT`), before that lock is let go.
    ///
    /// During an in-flight collector's pass (OSP6) it is that pass's barrier instead (`shade_inflight`).
    pub fn shade(&self, id: ObjId) {
        match self.phase() {
            Phase::Idle => return,
            Phase::Inflight => return self.shade_inflight(id),
            Phase::Marking | Phase::Freeing => {}
        }
        let epoch = self.epoch();
        if self.cells.published(id.index) != Some(id.gen) {
            return;
        }
        let m = self.cells.mark(id.index);
        if m == epoch || m == epoch | GREY {
            return;
        }
        // (the count first, then the mark: the count is never below the grey slots, so the marker never ends with one left)
        self.greys.fetch_add(1, SeqCst);
        let old = self.cells.swap_mark(id.index, epoch | GREY);
        if old & GREY != 0 {
            self.greys.fetch_sub(1, SeqCst);
        }
    }

    /// Set slot `i`'s mark to `m` (not grey), keeping the count of grey slots: what a slot's reuse and the marker do.
    /// A mark `old` was replaced by a compare-and-swap of the in-flight collector (OSP6): if it was grey (a whole sweep's, left by a barrier that raced its
    /// end), the count of grey slots loses it, or the next whole sweep's marking would wait for a grey that is nowhere.
    pub(crate) fn mark_replaced(&self, old: u64) {
        if old & GREY != 0 {
            self.greys.fetch_sub(1, SeqCst);
        }
    }

    fn set_mark(&self, i: u32, m: u64) -> u64 {
        let old = self.cells.swap_mark(i, m);
        if old & GREY != 0 {
            self.greys.fetch_sub(1, SeqCst);
        }
        old
    }

    /// Is slot `i` reached by the running (or last) sweep (black or grey)? (Not inlined: `free_some`'s frame stays small, KT13.)
    #[inline(never)]
    fn reached(&self, i: u32, epoch: u64) -> bool {
        self.cells.mark(i) & !GREY == epoch
    }

    /// Make slot `i` black if it is grey: true when it was (its references are the caller's to follow).
    /// (A grey mark of an earlier pass, which a pass that ended leaves nowhere, would be made white for this one.)
    fn blacken(&self, i: u32, epoch: u64) -> bool {
        let m = self.cells.mark(i);
        if m & GREY == 0 {
            return false;
        }
        let to = if m == epoch | GREY { epoch } else { m & !GREY };
        self.set_mark(i, to) == epoch | GREY
    }
}

/// What a creating call that was refused for want of room waits for (KSC6): the drops (`Registry::room_step`) a pass must have covered before the refusal may stand.
/// One per call, made fresh for each call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomWait {
    /// The events the pass this call waits for must have covered (`NONE`: the call has not waited yet).
    covered_by: u64,
    /// The registry's count of passes that ended unfinished (T177: no memory to finish) when the call first waited (its low 32 bits: only a change matters).
    unfinished_seen: u32,
    /// The covering passes that ended and left the retry refused again (at most [`ROOM_PASSES`]: a refusal of a call whose own limit is what it met is not
    /// held up for ever by other processes' garbage).
    passes: u8,
    /// The call has waited at least once (`unfinished_seen` is set).
    started: bool,
    /// The decision of the last refused attempt, made in the section that refused it: wait for a pass and make the call again (the kernel's `room_decide`).
    pub wait: bool,
}

/// The covering passes a creating call waits through before its refusal stands (a job's own limit, or a thief that takes every freed slot, would otherwise
/// hold it for as long as other processes make garbage).
pub const ROOM_PASSES: u8 = 2;

impl RoomWait {
    const NONE: u64 = u64::MAX;

    pub const fn new() -> RoomWait {
        RoomWait {
            covered_by: RoomWait::NONE,
            unfinished_seen: 0,
            passes: 0,
            started: false,
            wait: false,
        }
    }
}

/// What a trigger that only asks decided (SFU7, OD306): `wake` when the collector must be woken (the asking is new: do it outside the section), `lift` when it must
/// be lifted above the ordinary threads (`collector::lift_in_section`, in the section that decided).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    pub wake: bool,
    pub lift: bool,
}

/// What a refused creating call does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomStep {
    /// The refusal stands: no pass that began after it could free room.
    Answer,
    /// Help the pass by at most one slice, then make the call again after a preemption point.
    Wait,
}

/// What one slice of a sweep did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepStep {
    /// The sweep is not finished: call `sweep_step` again (between slices the owner may do anything, including mutate the graph: the
    /// barrier, `Registry::shade`, keeps what is reachable marked).
    More,
    /// The sweep is finished; this many objects were freed (at least this many: an object that dies through the release cascade of an
    /// earlier slice's victim is not counted; `sweep`, which frees in one slice, counts exactly).
    Done(usize),
}

#[cfg(feature = "std-cells")]
impl<T: Object> Default for Registry<T> {
    fn default() -> Self {
        Registry::new()
    }
}

/// The references one section of a release or of a sweep's freeing slice pays (T206: 256 units at most).
pub const RELEASE_UNITS: usize = 256;

impl<T: Object> Registry<T> {
    /// A registry over the host tests' store of cells (`StdCells`, feature `std-cells`).
    #[cfg(feature = "std-cells")]
    pub fn new() -> Registry<T> {
        Registry::with_cells(alloc::sync::Arc::new(crate::stdcells::StdCells::new()))
    }

    /// A registry whose slots live in `cells` (an empty store: the kernel's `klock::objcells::SpinCells`, OSP4).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the registry is made once, by `UserState::new`)
    pub fn with_cells(cells: alloc::sync::Arc<dyn SlotCells<T>>) -> Registry<T> {
        let mut r = Registry {
            shared: alloc::sync::Arc::new(Shared::new(cells.clone())),
            cells,
            stash: ChunkVec::new(),
            threshold: SWEEP_MIN,
            dying: crate::dying::Dying::new(),
            ledger: None,
            bracket: None,
            mark_work: ChunkVec::new(),
            cursor: 0,
            grey_cursor: 0,
            tracked: crate::fmap::FMap::new(),
            scan: ChunkVec::with_capacity(64),
            swept: 0,
            roots_pending: false,
            mark_incomplete: false,
            timers: crate::timer::TimerSet::new(),
            wanted: false,
            began_at: 0,
            ended_at: 0,
            last_freed: 0,
            unfinished: 0,
            lift_for: false,
            unproductive: false,
            short: core::sync::atomic::AtomicBool::new(false),
            slices: 0,
            #[cfg(feature = "fault-collect-restart")]
            restart_due: false,
        };
        r.prealloc();
        r
    }

    /// The tables' first room (a frame of its own: KT13): the two work lists sized for `PREALLOC_SLOTS` objects, as before the
    /// tables were chunked (the slots themselves are made a chunk at a time as creations need them, OSP5); `reserve_for` grows the table to the live count before
    /// an object is made, a block of the stated order at a time (OD227 point 7). A failure here is a failure to start (boot, the tests).
    #[inline(never)]
    #[allow(clippy::panic)] // INVARIANT: boot and the tests make the registry; out of memory there nothing can run
    fn prealloc(&mut self) {
        // (OSP5: the list starts with the room a full path's `reserve_tables` adds over the live count, so the first lock-free creations have list room before
        // any full-path creation grew it)
        // (WOB2: every registry observes: the holder of its section turns that on, `Owned::new`, `ObjsCx::obs_enable`, once the section's answer has its room)
        let ok = reserve_to(&mut self.mark_work, LIST_SLACK).is_ok();
        if !ok {
            panic!("the object registry's first room");
        }
        self.note_list_room();
    }

    /// Store the list's room for objects (`Shared::list_room`, KT9, OSP5): the capacity of the one list a pass pushes to (ORG1: a destruction pushes none).
    fn note_list_room(&mut self) {
        self.shared
            .list_room
            .store(self.mark_work.capacity(), SeqCst);
    }

    /// The threshold trigger's mark, kept with its mirror (`Shared::hint_threshold`, OSP5).
    fn set_threshold(&mut self, t: usize) {
        self.threshold = t;
        self.shared.hint_threshold.store(t, SeqCst);
    }

    /// A pass asked for (or not), kept with its mirror (`Shared::hint_wanted`, OSP5).
    fn set_wanted(&mut self, w: bool) {
        self.wanted = w;
        self.shared.hint_wanted.store(w, SeqCst);
    }

    /// [`Shared::bound_reserve`].
    pub fn bound_reserve(&self, obj: ObjId) -> Result<(), crate::fmap::NoMem> {
        self.shared.bound_reserve(obj)
    }

    /// [`Shared::bound_unreserve`].
    pub fn bound_unreserve(&self, obj: ObjId) {
        self.shared.bound_unreserve(obj);
    }

    /// The binding in `slot` of `port` no longer names `obj` (removal never allocates; O(log n) to find, O(n / CHUNK) when a chunk is freed or
    /// merged: `binds`): one take of `obj`'s lock. A dead `obj` has nothing to remove.
    pub fn bound_remove(&self, obj: ObjId, port: ObjId, slot: u32) {
        bound_remove_in(&*self.cells, obj, port, slot);
    }

    /// [`Shared::with_bound_pair`].
    pub fn with_bound_pair<R>(
        &self,
        obj: ObjId,
        port: ObjId,
        slot: u32,
        f: impl FnOnce(&mut T::Q) -> Option<R>,
    ) -> Option<R> {
        self.shared.with_bound_pair(obj, port, slot, f)
    }

    /// [`Shared::bound_next`].
    pub fn bound_next(&self, obj: ObjId, after: Option<(ObjId, u32)>) -> Option<(ObjId, u32)> {
        self.shared.bound_next(obj, after)
    }

    /// Does `obj`'s list have the binding in `slot` of `port` (audits)?
    pub fn bound_has(&self, obj: ObjId, port: ObjId, slot: u32) -> bool {
        self.with_slot(obj, |s| {
            s.binds
                .as_ref()
                .is_some_and(|b| b.contains_key(&(port, slot)))
        })
        .unwrap_or(false)
    }

    /// The largest block `obj`'s list of bindings holds, in bytes (the tests of the block rule, OD227 point 7): 0 for an object bound by nothing.
    pub fn bound_largest_block(&self, obj: ObjId) -> usize {
        self.with_slot(obj, |s| s.binds.as_ref().map_or(0, |b| b.largest_block()))
            .unwrap_or(0)
    }

    /// Did an add find no reserved room (it must never: `bound_reserve` comes first)?
    pub fn bound_short_inserts(&self) -> u32 {
        self.shared.short_binds()
    }

    /// How many bindings the objects' lists record, over every live object (audits; O(slots)).
    pub fn bound_pairs(&self) -> usize {
        (0..self.cells.len())
            .filter_map(|i| self.live_at(i))
            .map(|id| {
                self.with_slot(id, |s| s.binds.as_ref().map_or(0, |b| b.len()))
                    .unwrap_or(0)
            })
            .sum()
    }

    /// How many slots the registry has (live or not): `live_at` walks them without allocating.
    pub fn slot_count(&self) -> usize {
        self.cells.len()
    }

    /// The id of the live object in slot `i`, if there is one.
    pub fn live_at(&self, i: usize) -> Option<ObjId> {
        let index = u32::try_from(i).ok()?;
        let gen = self.cells.published(index)?;
        Some(ObjId { index, gen })
    }

    /// Work the ports' ready lists have cost (see the field).
    pub fn port_units(&self) -> u64 {
        self.shared.port_units()
    }

    /// Count `n` more units of port work (a poll's look at what it takes).
    pub fn port_units_add(&self, n: u64) {
        self.shared.port_units_add(n);
    }

    /// How many port bindings name `obj` (at least: see `Slot::watchers`).
    pub fn watch_count(&self, obj: ObjId) -> u32 {
        self.with_slot(obj, |s| s.watchers).unwrap_or(0)
    }

    /// The kernel id of a live object: a counter value from 1, assigned at creation, never reused (what `object_get_info`'s HANDLE_BASIC reports).
    pub fn koid(&self, id: ObjId) -> Option<u64> {
        self.with_slot(id, |s| s.koid)
    }

    /// Room for `n` more objects (the admission every creating call makes first, PL8 and CNT1): NO_MEMORY when the live and promised objects
    /// and these would pass the cap, or when the koids left would not cover the promised objects and these (the last value, `u64::MAX`, is
    /// never issued: the counter refuses at its end, it does not wrap or repeat). Changes nothing.
    ///
    /// The full path (this, then `create_charged`, under `OBJ0`, one call at a time) stays exact while lock-free creations ([`Shared::create`]) run
    /// beside it: those stop [`CREATE_SLACK`] short of the cap and of the koids' end, and `n` is never more than the slack (a creating call makes
    /// one or two objects), so whatever they make between this admission and the creation it admits leaves room for the `n` admitted here.
    pub fn admit(&self, n: usize) -> Result<(), abi::status::Status> {
        let want = self.promised().saturating_add(n);
        let koids_left = u64::MAX.saturating_sub(self.next_koid());
        if self.live().saturating_add(want) > self.cap() || want as u64 > koids_left {
            return Err(abi::status::Status::NoMemory);
        }
        Ok(())
    }

    /// The koid the next object gets (audits and the end-of-range boot).
    pub fn next_koid(&self) -> u64 {
        self.shared.next_koid.load(SeqCst)
    }

    /// For test builds (`ff=koid:<n>`): the next object gets koid `n` (at boot, before any lock-free creation).
    pub fn fast_forward_koid(&mut self, n: u64) {
        self.shared.next_koid.store(n.max(1), SeqCst);
    }

    /// For test builds (`ff=objgen:<n>`): slots never used before start at generation `n`, so the retirement of an exhausted slot is reached in a few
    /// reuses.
    pub fn set_first_generation(&mut self, n: u64) {
        self.shared.first_gen.store(n.min(GEN_LAST), SeqCst);
    }

    /// Store an object with one reference (the caller's, to be moved into a handle). It is not
    /// charged to any job.
    pub fn create(&mut self, obj: T) -> ObjId {
        self.create_charged(obj, None)
    }

    /// Like `create`, for an object the caller has charged to `job` (one object): destroying it
    /// credits it at once (to the ledger bound, `bind_ledger`).
    pub fn create_in(&mut self, obj: T, job: JobId) -> ObjId {
        self.create_charged(obj, Some(job))
    }

    /// `create` / `create_in` with the job as an option.
    #[allow(clippy::expect_used)] // INVARIANT: `reserve_for`, which every kernel creating call passes first, stashed a slot for it; a host test that skips it takes one from the store, which grows (an allocation; out of memory there nothing runs)
    pub fn create_charged(&mut self, obj: T, job: Option<JobId>) -> ObjId {
        self.create_charged_with(|_| obj, job)
    }

    /// `create_charged` for an object that holds its own koid (a process object's id is its koid, KERNEL-V1-SPEC 3.3): the koid is taken first and
    /// `make` builds the object from it. Reading `next_koid` and then creating is a race, since lock-free creations (`Shared::create`) take koids
    /// beside this one with no lock in common (the ledger-scale fix, OD343). `make` must not panic: the koid and the live count are taken by then.
    #[allow(clippy::expect_used)] // INVARIANT: as `create_charged`'s
    pub fn create_charged_with(
        &mut self,
        make: impl FnOnce(u64) -> T,
        job: Option<JobId>,
    ) -> ObjId {
        self.shared.live.fetch_add(1, SeqCst);
        // (a u64 counter from 1 that never repeats, CNT1: `admit`, which every creating call passes first, refuses the creation that would need
        // the last value, u64::MAX, so it is never issued and the counter never stops on a value it has handed out; an atomic, because lock-free
        // creations take koids beside this, `Shared::create`)
        let koid =
            update_u64(&self.shared.next_koid, |k| Some(k.saturating_add(1))).unwrap_or_else(|k| k);
        debug_assert!(
            koid < u64::MAX,
            "an object made past the koid admission (CNT1)"
        );
        let obj = make(koid);
        let key = obj.track_key();
        let index = self
            .stash
            .pop()
            .or_else(|| self.cells.take_free())
            .expect("a slot for the object");
        let id = self.shared.place(index, obj, job, koid);
        // (the room was made by `reserve_tracked`: the insert does not allocate)
        if let Some(key) = key {
            self.tracked.insert_reserved((key, id), ());
        }
        id
    }
}

/// (`with_slot_pair`'s unreachable arm, a frame of its own: the closure that takes `f` always sets the result.)
#[cold]
#[allow(clippy::panic)] // INVARIANT: not reached: the store runs a closure it is given at most once, and the one that takes `f` sets the result
fn f_taken_without_result() -> ! {
    panic!("a slot closure ran without a result")
}

impl<T: Object> Registry<T> {
    /// Run `f` on slot `i` under its lock, whatever it holds (`None`: no such slot).
    pub(crate) fn at<R>(&self, i: u32, f: impl FnOnce(&mut Slot<T>) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut out = None;
        self.cells.with(i, &mut |s| {
            if let Some(f) = f.take() {
                out = Some(f(s));
            }
        });
        out
    }

    /// Run `f` on the slot of live object `id` under its lock (`None`: `id` names no live object, and `f` did not run).
    pub(crate) fn with_slot<R>(&self, id: ObjId, f: impl FnOnce(&mut Slot<T>) -> R) -> Option<R> {
        self.at(id.index, |s| {
            (s.gen == id.gen && s.obj.is_some()).then(|| f(s))
        })
        .flatten()
    }

    /// Run `f` on live object `id` under its lock (`OBJ`, OSP4): the one way to read or change an object. `None` when `id` names no live object (and `f`
    /// did not run). `f` must not reach `id` again, nor an object of a lower index (the order), nor take what comes before `OBJ` (`HT`).
    pub fn with_obj<R>(&self, id: ObjId, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.at(id.index, |s| {
            if s.gen != id.gen {
                return None;
            }
            s.obj.as_mut().map(f)
        })
        .flatten()
    }

    /// Run `f` on the slots of `a` and `b` (two ids: an object and its peer, a binding's object and its port), both locked, the lower index first (the
    /// order two `OBJ` locks are taken in); `f` gets them in the order of the arguments, `None` for one that is not live. Two ids of one slot are one
    /// object at most: the slot is locked once and given for the id it is live under.
    pub(crate) fn with_slot_pair<R>(
        &self,
        a: ObjId,
        b: ObjId,
        f: impl FnOnce(Option<&mut Slot<T>>, Option<&mut Slot<T>>) -> R,
    ) -> R {
        slot_pair(&*self.cells, a, b, f)
    }

    /// `with_slot_pair` for the objects: `f` gets `a`'s and `b`'s objects (`None` for one that is not live), both locked, the lower index first.
    pub fn with_pair<R>(
        &self,
        a: ObjId,
        b: ObjId,
        f: impl FnOnce(Option<&mut T>, Option<&mut T>) -> R,
    ) -> R {
        self.with_slot_pair(a, b, |x, y| {
            f(
                x.and_then(|s| s.obj.as_mut()),
                y.and_then(|s| s.obj.as_mut()),
            )
        })
    }

    /// Run `f` on what live object `id`'s second lock keeps (class `Portq`). `None` when `id` names no live object.
    pub fn with_q<R>(&self, id: ObjId, f: impl FnOnce(&mut T::Q) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut out = None;
        self.cells.with_q_of(id, &mut |q| {
            if let Some(f) = f.take() {
                out = Some(f(q));
            }
        });
        out
    }

    /// Put `q` under live object `id`'s second lock as its own (a port's creation): what the slot's last object left there is dropped and the stamp
    /// names `id` ([`QCell`]), in one take. False if `id` is not live.
    pub fn q_open(&self, id: ObjId, q: T::Q) -> bool {
        self.shared.q_open(id, q)
    }

    /// The bytes live object `id` holds of its job's queued-data budget: its body's and, for a port, what its second lock keeps (an audit's sum).
    pub fn charged_bytes(&self, id: ObjId) -> Option<usize> {
        let (bytes, port) = self.with_obj(id, |o| (o.charged_bytes(), o.is_port()))?;
        let q = if port {
            self.with_q(id, |q| T::q_charged(q)).unwrap_or(0)
        } else {
            0
        };
        Some(bytes.saturating_add(q))
    }

    /// The store of cells (the kernel keeps its concrete store besides, for the calls that run without the registry's owner, OSP4).
    pub fn cells(&self) -> &alloc::sync::Arc<dyn SlotCells<T>> {
        &self.cells
    }

    /// Is `id` a live object (its slot's published generation, read with no lock)?
    pub fn is_alive(&self, id: ObjId) -> bool {
        self.cells.published(id.index) == Some(id.gen)
    }

    /// The per-kind rights bits object `id` accepts (`Object::kind_rights_mask`); 0 for an object that is gone (the handle table's duplicate and replace ask it,
    /// so that they do not index the registry themselves, OSP1).
    pub fn kind_rights_mask_of(&self, id: ObjId) -> u32 {
        self.with_obj(id, |o| o.kind_rights_mask()).unwrap_or(0)
    }

    /// The job a live object is charged to (`None`: it is not charged).
    pub fn job_of(&self, id: ObjId) -> Option<JobId> {
        self.shared.job_of(id)
    }

    /// Bind the job ledger destroyed charged objects are credited to (LGS3, OD342): the kernel's at boot; a host world's at its first charged creation
    /// (`ipc::Quota`). A registry has one ledger: a second bind of another is a caller's bug (debug-asserted; the first stays).
    pub fn bind_ledger(&mut self, jobs: &crate::job::Jobs) {
        match &self.ledger {
            Some(l) => debug_assert!(l.same(jobs), "a registry charges one ledger"),
            None => {
                self.ledger = Some(jobs.clone());
                self.shared.bound.store(true, SeqCst);
            }
        }
    }

    /// Run every destruction's credit through `bracket` (LGS3, the Fable review: the kernel's enters the job ledger's gate around it, as every other
    /// charge and credit does, so the audit's reading of the ledger never falls between a credit's steps, whichever lock the destruction holds).
    pub fn bind_ledger_bracket(&mut self, bracket: fn(&mut dyn FnMut())) {
        self.bracket = Some(bracket);
    }

    /// The ledger bound (`bind_ledger`).
    pub fn ledger(&self) -> Option<&crate::job::Jobs> {
        self.ledger.as_ref()
    }

    /// The most objects that may be live.
    pub fn cap(&self) -> usize {
        self.shared.cap.load(SeqCst)
    }

    /// The most bytes that may be queued in all channels and sockets together.
    pub fn ipc_cap(&self) -> usize {
        self.shared.ipc_cap()
    }

    /// Set the backstops (PL8, at boot, before objects exist in numbers): the tables grow as objects are made (`reserve_one`), so a large cap
    /// reserves nothing.
    pub fn set_caps(&mut self, objects: usize, ipc_bytes: usize) {
        self.shared.cap.store(objects, SeqCst);
        self.shared.ipc_cap.store(ipc_bytes, Relaxed);
        // (the threshold stays below the cap it was made for: a lowered cap, as a test kernel's row sets, is not one that garbage may fill before the next pass)
        let t = self
            .threshold
            .min(self.cap().saturating_sub(4).saturating_sub(self.promised()));
        self.set_threshold(t);
    }

    /// Bytes currently counted by the meter.
    pub fn meter(&self) -> usize {
        self.shared.meter()
    }

    pub fn meter_sub(&self, n: usize) {
        self.shared.meter_sub(n);
    }

    /// `Shared::meter_try_add`: `n` bytes on the meter if they fit under the cap, in one atomic step (OSP4 re-review finding 3).
    pub fn meter_try_add(&self, n: usize) -> bool {
        self.shared.meter_try_add(n)
    }

    /// The number of live objects: the leak counter of the tests.
    /// Every live object's id (for tests and audits; O(slots); in blocks of the stated order, OD227 point 7).
    pub fn live_ids(&self) -> ChunkVec<ObjId> {
        (0..self.cells.len())
            .filter_map(|i| self.live_at(i))
            .collect()
    }

    pub fn live(&self) -> usize {
        self.shared.live()
    }

    pub fn refs(&self, id: ObjId) -> Option<u32> {
        self.with_slot(id, |s| s.refs)
    }

    /// Take another reference. `false` if the id is not live.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: refs is bounded by the handle quota
    pub fn retain(&mut self, id: ObjId) -> bool {
        self.with_slot(id, |slot| slot.refs += 1).is_some()
    }

    /// Drop a reference; destroy the object, and whatever that frees in turn, when it was the last (ORG1: on the **installed dying list**, the call's own,
    /// [`Registry::install_dying`]; a body that needs the owner's cleanup waits on it for its payer, `dying_step`).
    pub(crate) fn release_with(&mut self, ans: &mut Answer, id: ObjId) {
        self.dy(ans, |d, e| {
            d.release(e, id);
            d.pay(e, usize::MAX);
        });
    }

    /// Drop a reference and pay nothing: the object's destruction begins if it was the last, and everything it frees waits on the installed dying list for its
    /// payer (ORG1: `HandleTable::close`, a hot call's references the full path gives back).
    pub(crate) fn release_later_with(&mut self, ans: &mut Answer, id: ObjId) {
        self.dy(ans, |d, e| d.release(e, id));
    }

    /// `release`, but pays no more than `budget` units (the reference given up, the references destroying objects frees in turn, and the bodies finished); what
    /// is left stays on the installed dying list for `release_step` (T206: a close that frees a chain of thousands is many sections, not one). Returns
    /// true when nothing is left to pay (a body waiting for its owner's cleanup is not: `dying_step`).
    pub(crate) fn release_bounded_with(
        &mut self,
        ans: &mut Answer,
        id: ObjId,
        budget: usize,
    ) -> bool {
        self.dy(ans, |d, e| {
            d.release(e, id);
            d.pay(e, budget);
        });
        !self.dying.pending()
    }

    /// Pay up to `budget` units of the installed dying list (see `release_bounded`). True when nothing is left to pay.
    pub(crate) fn release_step_with(&mut self, ans: &mut Answer, budget: usize) -> bool {
        self.dy(ans, |d, e| {
            d.pay(e, budget);
        });
        !self.dying.pending()
    }

    /// One slice of the call's payment (ORG1): up to `budget` units of the installed list, then, once nothing else is left to pay, **one body that needs the owner's
    /// cleanup** in `out`, its slot released. The payer runs the cleanup with **no lock held** and steps again until [`StepOut::more`] is false.
    pub(crate) fn dying_step_with(
        &mut self,
        ans: &mut Answer,
        budget: usize,
        out: &mut Option<T>,
    ) -> crate::dying::StepOut {
        self.dy(ans, |d, e| d.step(e, budget, out))
    }

    /// The list of destructions the section that runs now has begun (see the field).
    pub fn dying(&self) -> &crate::dying::Dying {
        &self.dying
    }

    /// Install the list of the call whose section opens (`d`), and get the list the registry held (the empty one, between sections: nothing is paid by a call
    /// other than the one that began it). The section's end installs the empty list again and keeps what comes back for the call.
    pub fn install_dying(&mut self, d: crate::dying::Dying) -> crate::dying::Dying {
        // (negative control `fault-dying-shared`: one list for every call; an empty list is not put back, a section's own copy is, over what is there)
        #[cfg(feature = "fault-dying-shared")]
        if d.is_empty() {
            return self.dying;
        }
        core::mem::replace(&mut self.dying, d)
    }

    /// The slices of owed references paid since boot (a slice is at most `RELEASE_UNITS` references), by whoever paid them.
    pub fn slices_paid(&self) -> u64 {
        self.shared.slices_paid()
    }

    /// `Shared::dying_owed`: `(references owed, shells outstanding)` over every dying list.
    pub fn dying_owed(&self) -> (u64, u64) {
        self.shared.dying_owed()
    }

    /// What a destruction reaches, built from this registry's own parts (split borrows), and the installed list: `f` runs over them.
    fn dy<R>(
        &mut self,
        ans: &mut Answer,
        f: impl FnOnce(&mut crate::dying::Dying, &mut crate::dying::DyEnv<'_, T>) -> R,
    ) -> R {
        let Registry {
            dying,
            shared,
            timers,
            tracked,
            ledger,
            bracket,
            ..
        } = self;
        let bracket = *bracket;
        let credit =
            |job: JobId, bytes: usize, record: u64| credit_now(ledger, bracket, job, bytes, record);
        let mut env = crate::dying::DyEnv {
            shared: &**shared,
            timers,
            ans,
            credit: &credit,
            tracked,
        };
        f(dying, &mut env)
    }

    /// Make room to list one object with a `track_key`; the caller creates it next (`job_object_create`).
    pub fn reserve_tracked(&mut self) -> Result<(), abi::status::Status> {
        self.tracked
            .reserve(1)
            .map_err(|_| abi::status::Status::NoMemory)
    }

    /// The live object listed under `key` after `after` (from the first when `None`), in id order: a walk of one key's objects that holds no
    /// borrow between steps, so the caller may change each object it finds.
    pub fn tracked_next(&self, key: u64, after: Option<ObjId>) -> Option<ObjId> {
        use core::ops::Bound::{Excluded, Included, Unbounded};
        let lower = match after {
            Some(a) => Excluded((key, a)),
            None => Included((key, ObjId { index: 0, gen: 0 })),
        };
        self.tracked
            .range((lower, Unbounded))
            .next()
            .and_then(|(&(k, id), _)| (k == key).then_some(id))
    }

    /// Every listed object (`track_key`), in key order.
    pub fn tracked(&self) -> impl Iterator<Item = ObjId> + '_ {
        self.tracked.keys().map(|&(_, id)| id)
    }

    /// Make room for one more object: the caller creates the object only after this returned `Ok`. (ORG1: destroying it needs no room, KT9.)
    pub fn reserve_one(&mut self) -> Result<(), abi::status::Status> {
        self.reserve_for(1)
    }

    /// `reserve_one` for `n` objects made together (a channel or a socket makes two).
    pub fn reserve_for(&mut self, n: usize) -> Result<(), abi::status::Status> {
        // (the table a pass pushes to: a place for every live object and every promised one, T257)
        let want = self
            .live()
            .saturating_add(self.promised())
            .saturating_add(n);
        // (the tables every creation and destruction pushes to are grown here, before the object exists, by doubling, and not reserved for the
        // most objects there can be: with the cap derived from RAM that would be 100 MB at 4 GiB, PL8)
        self.reserve_tables(want)?;
        // (and a vacant slot for each object to be made, promised ones included, taken now: the creation itself takes nothing from the store's pool,
        // whose growth allocates, OSP5)
        self.stash_slots(self.promised().saturating_add(n))
    }

    /// At least `want` vacant slots in the stash (OSP5): NO_MEMORY when the store cannot grow; the slots taken before a refusal stay stashed.
    fn stash_slots(&mut self, want: usize) -> Result<(), abi::status::Status> {
        reserve_to(&mut self.stash, want)?;
        while self.stash.len() < want {
            let Some(i) = self.cells.take_free() else {
                return Err(abi::status::Status::NoMemory);
            };
            self.stash.push(i);
        }
        Ok(())
    }

    /// The vacant slots the registry holds for its next creations (`reserve_for`).
    pub fn stashed(&self) -> usize {
        self.stash.len()
    }

    /// Room in every table for `want` objects.
    fn reserve_tables(&mut self, want: usize) -> Result<(), abi::status::Status> {
        // (OSP5: twice the slack over what this creation needs, so the lock-free creations that `Shared::create` admits below `list_room` less the
        // slack have room too, and a creation of the full path buys at least `CREATE_SLACK` lock-free ones before the next one must grow the list)
        let want = want.saturating_add(LIST_SLACK);
        reserve_to(&mut self.mark_work, want)?;
        self.note_list_room();
        Ok(())
    }

    /// Promise the room of one object to be made later with nothing allocated (`create_promised`): NO_MEMORY when the cap, counting the live and the
    /// promised objects, is reached or the tables cannot grow. Nothing changes on `Err`.
    pub fn promise(&mut self) -> Result<(), abi::status::Status> {
        self.admit(1)?;
        self.reserve_for(1)?;
        self.shared.promised.fetch_add(1, SeqCst);
        Ok(())
    }

    /// Give back a promise that will not be used.
    pub fn unpromise(&mut self) {
        debug_assert!(
            self.promised() > 0,
            "a promise given back that was not made"
        );
        self.shared.unpromise();
    }

    /// The objects promised and not made yet.
    pub fn promised(&self) -> usize {
        self.shared.promised.load(SeqCst)
    }

    /// Make an object in room `promise` made (charged to `job` by the caller, as `create_charged`): allocates nothing.
    pub fn create_promised(&mut self, obj: T, job: Option<JobId>) -> ObjId {
        debug_assert!(
            self.promised() > 0,
            "an object made on a promise that was not made"
        );
        self.shared.unpromise();
        self.create_charged(obj, job)
    }

    /// Has the number of live objects grown enough that the owner should call `sweep`
    /// (with every handle table's objects as roots) before creating more? Cycles of
    /// objects that hold each other are garbage reference counting cannot see, so a
    /// process that makes them in a loop must not be allowed to grow memory without
    /// bound until it dies (decision OD37).
    pub fn needs_sweep(&self) -> bool {
        self.trigger_count() > self.threshold
    }

    /// What the collector's trigger counts (OSP6, OD324): the objects with a reference in a queued message (garbage that counting cannot free is
    /// always among them: a cycle is closed only through queues), or, under the negative control `fault-collect-live-trigger`, KSC6's live objects.
    pub fn trigger_count(&self) -> usize {
        if LIVE_TRIGGER {
            self.live()
        } else {
            self.shared.inflight()
        }
    }

    /// The trigger's mark after a pass (OD37 as OSP6 has it): twice what the trigger counts, at least `SWEEP_MIN`, never so close to the cap that every
    /// creation asks while the objects are all reachable (the promised objects take their room from the cap too: T257).
    pub(crate) fn reset_threshold(&mut self) {
        let t = SWEEP_MIN
            .max(self.trigger_count().saturating_mul(2))
            .min(self.cap().saturating_sub(4).saturating_sub(self.promised()));
        self.set_threshold(t);
    }

    /// The trigger's mark (OSP6: of the objects in flight).
    pub fn threshold(&self) -> usize {
        self.threshold
    }

    /// Ask for a pass (KSC6: a trigger only asks; the collector thread, or a creation short of room, begins it). True when the asking is new, so the caller
    /// wakes the collector (a request already made has woken it, and a pass that has not begun yet will cover this one too).
    pub fn want_pass(&mut self) -> bool {
        let was = self.wanted;
        self.set_wanted(true);
        !was
    }

    /// Is a pass asked for and not begun?
    pub fn pass_wanted(&self) -> bool {
        self.wanted
    }

    /// Has garbage outrun the passes? (the count has passed half as much again as the threshold the last pass left: the collector is lifted above the ordinary threads until a pass ends, KSC6, OD301.)
    pub fn overdue(&self) -> bool {
        self.trigger_count() > self.threshold.saturating_add(self.threshold / 2)
    }

    /// Can a pass that begins now free anything it could not before? Garbage is made only by an event (a reference dropped while its object lives on, a handle
    /// moved into a message), and a pass that began after the last one has seen all the garbage there is; so a pass is worth asking for exactly when an event
    /// came after the latest pass began (SFU7: the triggers that ask for want of memory ask only then, so a caller that is refused over and over, or a machine
    /// that stays short of memory with nothing to collect, does not keep the collector running).
    pub fn garbage_possible(&self) -> bool {
        self.shared.events() != self.began_at
    }

    /// The memory-pressure trigger (SFU7, OD306), called in a section of a creating call and where the pressure level is brought to the objects: at LOW or CRITICAL
    /// (the levels memd reads, `pressure::Level`; no frame-count threshold of its own) a pass is asked for if garbage may exist, and at CRITICAL (a refusal is close) the
    /// collector is lifted as well. LOW only asks: the machine has time, and the thread at its background priority runs the pass when a hart has nothing better to do.
    pub fn on_pressure(&mut self, level: crate::pressure::Level) -> Ask {
        if level == crate::pressure::Level::Normal {
            return Ask::default();
        }
        self.ask_and_lift(level == crate::pressure::Level::Critical)
    }

    /// The trigger of a refusal (SFU7, OD306): `vmo_create`, `process_create`, `thread_spawn`, `job_create` and a `channel_write` against the queue meter answer QUOTA or
    /// NO_MEMORY at once and wait for nothing; called in the section that refused the call, it asks for a pass (if garbage may exist) and lifts the collector, so
    /// the caller's retry meets what the pass freed. **Does no sweep work.**
    pub fn on_refusal(&mut self) -> Ask {
        self.ask_and_lift(true)
    }

    /// The common rule: a pass is asked for only when an event came after the latest pass began; the collector is lifted (if `lift`) when there is a pass to hurry,
    /// that is one asked for or **already running** (a pass that began before the request is not hurried by asking for another), unless the last pass freed nothing.
    fn ask_and_lift(&mut self, lift: bool) -> Ask {
        let possible = self.garbage_possible();
        let running = self.sweep_active() || self.wanted;
        if !possible && !running {
            return Ask::default();
        }
        let wake = possible && self.want_pass();
        let lift = lift && !self.unproductive;
        self.lift_for |= lift;
        Ask { wake, lift }
    }

    /// Is the lift still wanted? (Garbage has outrun the passes, or memory is CRITICAL: the collector goes back to its own priority when this is false, or a pass ends.)
    pub fn lift_wanted(&self, level: crate::pressure::Level) -> bool {
        self.lift_for
            || (!self.unproductive && (self.overdue() || level == crate::pressure::Level::Critical))
    }

    /// The threshold trigger (called by a creating call, in the section that created): garbage may have piled up when the count has passed the threshold of the
    /// last pass (`max(live * 2, SWEEP_MIN)` of its end, kept below the cap, OD37), and no pass runs (a running one resets the threshold when it ends). Asks for a
    /// pass; true when the caller must wake the collector. **Does no sweep work.**
    pub fn collect_due(&mut self) -> bool {
        self.shared.phase() == Phase::Idle && self.needs_sweep() && self.want_pass()
    }

    /// The trigger of a teardown (KSC6): `mark` is [`Registry::sweep_epoch`] read in the section that finished the drain of the dying process's handles. A pass that
    /// began after it has the handles no longer among its roots and covers the teardown; otherwise one is asked for (an older pass, running or not, does not
    /// cover it). True when the caller must wake the collector. **Does no sweep work and waits for nothing** (the process ends; the pass is the collector's).
    pub fn request_pass_after(&mut self, mark: u64) -> bool {
        self.shared.epoch() <= mark && self.want_pass()
    }

    /// A handle was taken out of a table to go into a message (`HandleTable::remove_for_transfer`): the object may now be held only by queues, so a cycle
    /// can have just become garbage. Counts as a garbage-making event.
    pub fn note_transfer(&mut self) {
        self.note_event();
    }

    fn note_event(&mut self) {
        self.shared.note_event();
        #[cfg(feature = "fault-collect-restart")]
        {
            self.restart_due = true;
        }
    }

    /// Note that a creation was refused for want of room that garbage may hold (the cap, a job's objects or kernel bytes: not a full handle table). `&self`: the
    /// refusal is made where the registry is only read.
    pub fn note_short(&self) {
        self.short
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }

    /// Read and clear the shortage note.
    pub fn take_short(&self) -> bool {
        self.short
            .swap(false, core::sync::atomic::Ordering::Relaxed)
    }

    /// Clear the shortage note (before a creating call, so that a refusal an earlier call made does not count for this one).
    pub fn clear_short(&self) {
        self.short
            .store(false, core::sync::atomic::Ordering::Relaxed);
    }

    /// The `sweep_step` calls that did work since the registry was made.
    pub fn slice_count(&self) -> u64 {
        self.slices
    }

    /// The objects the last pass that ended freed (0: none, or it ended unfinished).
    pub fn last_freed(&self) -> usize {
        self.last_freed
    }

    /// What a creating call that is refused for want of room does next (KSC6, OD297 layer 4): `short` says whether this refusal was for room (`take_short`).
    /// A call is made again after a pass that **began after its shortage** has ended, and answers (the refusal stands) only when that pass freed nothing, or when
    /// nothing has been dropped since a pass began (a pass cannot free what no drop made garbage). Until then it waits, and the kernel makes the call again
    /// after a preemption point; each round it does at most one bounded slice of the pass (`room_wait` in the kernel).
    pub fn room_step(&mut self, w: &mut RoomWait, short: bool) -> RoomStep {
        if !short {
            return RoomStep::Answer;
        }
        let seen = self.shared.events();
        // (a pass that ended unfinished, for want of memory, is not a pass that looked at everything: the call is answered, NO_MEMORY being true)
        if !w.started {
            w.started = true;
            w.unfinished_seen = self.unfinished as u32;
        }
        if self.unfinished as u32 != w.unfinished_seen {
            return RoomStep::Answer;
        }
        match w.covered_by {
            // the first refusal: wait for a pass that began after the last drop, unless one has already
            RoomWait::NONE => {
                if self.ended_at >= seen {
                    return RoomStep::Answer;
                }
            }
            target => {
                if self.ended_at < target {
                    // (the pass has not ended: still waiting)
                    self.want_pass();
                    return RoomStep::Wait;
                }
                // a pass that began after the shortage has ended and the call was refused again: answer if it freed nothing, if a new pass could free
                // nothing more, or if the call has been through its share of passes
                w.passes = w.passes.saturating_add(1);
                if self.last_freed == 0 || self.ended_at >= seen || w.passes >= ROOM_PASSES {
                    return RoomStep::Answer;
                }
            }
        }
        w.covered_by = seen;
        self.want_pass();
        RoomStep::Wait
    }

    /// Is a sweep in progress (between `sweep_begin` and its last `sweep_step`)?
    pub fn sweep_active(&self) -> bool {
        self.shared.phase() != Phase::Idle
    }

    /// The number of the last sweep begun (0 before the first): with [`Registry::request_pass_after`], what lets several teardowns share the passes that begin after their drains.
    pub fn sweep_epoch(&self) -> u64 {
        self.shared.epoch()
    }

    /// Start a sweep in slices (MM10, KERNEL-V1-SPEC 4.6): mark `roots` (the objects of every handle table, as for `sweep`) and return
    /// true, or false if a sweep is already running. Then call `sweep_step` until it says `Done`. **While a sweep runs, every new handle
    /// to an object must be shaded** (`HandleTable::insert` does it, which is why it takes the registry): a handle moved out of a queued
    /// message into a table would otherwise hide its object from the marker, which may already have passed the message's channel.
    pub fn sweep_begin(&mut self, roots: &[ObjId]) -> bool {
        if self.shared.phase() != Phase::Idle {
            return false;
        }
        self.shared.epoch.fetch_add(1, SeqCst); // (a u64 counter: it does not wrap in any lifetime)
                                                // (KSC6: whatever asked for a pass before this moment is covered by it: the garbage it wanted gone was made by drops this pass has seen)
        self.set_wanted(false);
        self.began_at = self.shared.events();
        self.shared.set_phase(Phase::Marking);
        self.mark_work.clear();
        self.mark_incomplete = false;
        self.cursor = 0;
        self.swept = 0;
        for &r in roots {
            self.shade(r);
        }
        true
    }

    /// Start a sweep whose roots the caller shades itself, a handle table at a time (`shade` for each object of a table, in as many slices as it likes, T206),
    /// and then `sweep_roots_done`: until then `sweep_step` marks but frees nothing. The barrier of `sweep_begin` holds from this call on, so a handle
    /// made or moved while the scan runs is a root already; a table that is closed meanwhile has nothing left to shade. Returns false if a sweep runs.
    pub fn sweep_begin_pending(&mut self) -> bool {
        if !self.sweep_begin(&[]) {
            return false;
        }
        self.roots_pending = true;
        true
    }

    /// Are the roots of the running sweep still being shaded?
    pub fn roots_are_pending(&self) -> bool {
        self.roots_pending
    }

    /// Every root has been shaded: the sweep may free what is unmarked.
    pub fn sweep_roots_done(&mut self) {
        self.roots_pending = false;
    }

    /// Mark `id` reachable if a sweep is running and it is not marked yet (the write barrier of the incremental sweep; a no-op when no sweep
    /// runs or `id` is not a live object). Its references are followed in a later slice.
    pub fn shade(&mut self, id: ObjId) {
        match self.shared.phase() {
            Phase::Idle => return,
            // (OSP6: an in-flight collector's pass has the one barrier, `Shared::shade`'s, whoever calls it)
            Phase::Inflight => return self.shared.shade_inflight(id),
            Phase::Marking | Phase::Freeing => {}
        }
        let epoch = self.shared.epoch();
        // (the mark is a word of the cell, outside the slot's lock: a shade takes no lock, OSP4)
        if self.cells.published(id.index) != Some(id.gen) {
            return;
        }
        let m = self.cells.mark(id.index);
        if m == epoch {
            return;
        }
        if m == epoch | GREY {
            // (grey through `Shared::shade`: blackened here and followed from the list, rather than found by the marker's scan)
            if self.shared.blacken(id.index, epoch) {
                self.mark_work.push(id);
            }
            return;
        }
        self.shared.set_mark(id.index, epoch);
        self.mark_work.push(id);
    }

    /// What calls reach with no `&mut Registry` (OSP4 phase 2): the kernel keeps a clone.
    pub fn shared(&self) -> &alloc::sync::Arc<Shared<T>> {
        &self.shared
    }

    /// Room for `cap` observer records (one per admitted thread). Only while the registry is the only owner of its shared part (boot, before the kernel
    /// takes its clone; the tests): `NoMem` otherwise, or for a smaller `cap`, which changes nothing.
    pub fn set_obs_capacity(&mut self, cap: usize) -> Result<(), crate::fmap::NoMem> {
        if cap <= self.shared.recs.capacity() {
            return Ok(());
        }
        let grown = self.shared.with_recs(cap);
        match alloc::sync::Arc::get_mut(&mut self.shared) {
            Some(s) => {
                *s = grown;
                Ok(())
            }
            None => Err(crate::fmap::NoMem),
        }
    }

    /// Debug check of the sweep's invariant (a) (T206): while a sweep runs, an object that goes into a queued message is not white (it was shaded
    /// by `remove_for_transfer` or born during the sweep), or a black channel could hold the only path to an object the sweep then frees.
    pub fn debug_assert_not_white(&self, id: ObjId) {
        debug_assert!(
            matches!(self.shared.phase(), Phase::Idle | Phase::Inflight)
                || self.cells.published(id.index) != Some(id.gen)
                || self.shared.reached(id.index, self.shared.epoch()),
            "a white object is going into a queued message during a sweep"
        );
    }

    /// One slice of the sweep: follow the references of up to `budget` marked objects, or (once everything reachable is marked) free the
    /// unmarked objects among the next `budget` slots. Between slices anything may happen to the object graph as long as new handles are
    /// shaded and nothing is unmarked. `More` until the last slice, which says how many objects the whole sweep freed.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: ids come from the registry's own slot table and index it; the cursor is below the slot count when used
    pub(crate) fn sweep_step_with(&mut self, ans: &mut Answer, budget: usize) -> SweepStep {
        // (OSP6: an in-flight collector's pass is not this sweep's to step)
        if matches!(self.shared.phase(), Phase::Idle | Phase::Inflight) {
            return SweepStep::Done(0);
        }
        self.slices = self.slices.wrapping_add(1);
        // (KSC6's negative control: a pass that starts over whenever the graph changed. Under churn that never stops, it never ends: condition 2 of the design note)
        #[cfg(feature = "fault-collect-restart")]
        if self.restart_due || self.shared.restart_due.swap(false, SeqCst) {
            self.restart_due = false;
            self.shared.epoch.fetch_add(1, SeqCst);
            self.mark_work.clear();
            self.cursor = 0;
            self.swept = 0;
            self.shared.set_phase(Phase::Marking);
            self.roots_pending = true;
            return SweepStep::More;
        }
        // marking (also after a shade that reached a white object while freeing: its references must be followed before anything is freed)
        let left = self.mark_some(budget);
        if !self.mark_work.is_empty() || self.roots_pending || self.shared.greys() > 0 {
            return SweepStep::More;
        }
        if self.mark_incomplete {
            // (T177: a reference could not be followed, so an unmarked object may be reachable: free nothing, and sweep again later)
            self.mark_incomplete = false;
            self.shared.set_phase(Phase::Idle);
            self.swept = 0;
            self.unfinished = self.unfinished.wrapping_add(1);
            self.pass_unfinished();
            return SweepStep::Done(0);
        }
        self.shared.set_phase(Phase::Freeing);
        // freeing
        self.free_some(ans, left);
        self.release_step_with(ans, RELEASE_UNITS);
        if self.cursor < self.cells.len() {
            return SweepStep::More;
        }
        self.reset_threshold();
        self.shared.set_phase(Phase::Idle);
        self.pass_ended(self.swept);
        SweepStep::Done(self.swept)
    }

    /// An in-flight collector's pass begins (OSP6, `collect::Pass::begin`): a new epoch, the phase that turns the barrier to the pass's, and the
    /// bookkeeping of `sweep_begin` (what asked before this moment is covered by it). False when a pass of either kind runs.
    pub(crate) fn inflight_begin(&mut self) -> bool {
        if self.shared.phase() != Phase::Idle {
            return false;
        }
        // (the epoch first, then the phase: a barrier that sees the phase compares marks with this epoch)
        self.shared.epoch.fetch_add(1, SeqCst);
        self.set_wanted(false);
        self.began_at = self.shared.events();
        self.shared.set_phase(Phase::Inflight);
        // (a barrier of the last pass that saw its epoch is finished before the stale stack is dropped: one that counted itself in `pending` before this
        // look is waited for, and one that did after finds the new epoch after its swap and does not push. Barriers are a few instructions with
        // preemption off; none of this pass can push yet, its gather not having marked a candidate)
        let mut spins = 0u64;
        while self.shared.pending.load(SeqCst) != 0 {
            core::hint::spin_loop();
            spins = spins.wrapping_add(1);
            debug_assert!(spins < 1 << 32, "a barrier never finished");
        }
        let _ = self.shared.take_greys();
        true
    }

    /// An in-flight collector's pass ended, having freed `freed` objects: the threshold reset from what is in flight now, the phase back to idle, the
    /// pass's coverage noted (`pass_ended`).
    pub(crate) fn inflight_end(&mut self, freed: usize) {
        self.reset_threshold();
        self.shared.set_phase(Phase::Idle);
        self.pass_ended(freed);
    }

    /// Count a slice of a pass (`slice_count`).
    pub(crate) fn note_slice(&mut self) {
        self.slices = self.slices.wrapping_add(1);
    }

    /// Doom the in-flight collector's candidate in slot `index` (OSP6, the pass of `epoch`): under its lock, the mark taken from `epoch | CAND` (one
    /// compare-and-swap: a barrier that made it live first keeps it), the object taken out and the slot's generation moved on; then its destruction begins
    /// as a last reference's does (`Dying::begin`: credit, meter, bindings, the observers and a port's queue), its peer is told, and the references its queue
    /// held are paid by the installed dying list (ORG1): each leaves the queues and is released, those to fellow candidates too (one that is doomed
    /// after finds the release stale, or is destroyed by it first and then skipped here). `None` when the slot held no candidate (or a dying object's body:
    /// no count).
    pub(crate) fn doom_candidate(
        &mut self,
        ans: &mut Answer,
        index: u32,
        epoch: u64,
    ) -> Option<()> {
        let cand = epoch | CAND;
        let cells = &self.cells;
        let (id, taken) = self
            .at(index, |slot| {
                if !slot.is_live() {
                    return None;
                }
                // (the mark decides, under this lock: a reference made outside the queues since the gather made it live through the barrier, and an
                // object placed in the slot since its candidate went was given its born mark under this lock before it was there, `place`)
                if !cells.cas_mark(index, cand, 0) {
                    return None;
                }
                let id = ObjId {
                    index,
                    gen: slot.gen,
                };
                Some((id, take_out(slot)))
            })
            .flatten()?;
        self.shared.infl_reset(index);
        self.destroy_doomed(ans, id, taken);
        Some(())
    }

    /// The destruction of an object a pass doomed (its count is not 0: the sweep took it out of its slot, `take_out`): begun on the installed dying list, its
    /// peer told. A frame of its own (KT13).
    #[inline(never)]
    fn destroy_doomed(&mut self, ans: &mut Answer, id: ObjId, taken: Taken<T>) {
        let peer = taken.0.peer();
        self.dy(ans, |d, e| {
            d.begin(e, id, taken);
            if let Some(peer) = peer {
                d.tell_peer(e, peer);
            }
        });
    }

    /// A pass finished, having freed `freed` objects: the events it covered are covered, and a creation that waited for it may answer if the retry fails again. (A pass
    /// that ended unfinished for want of memory, T177, covers nothing: it only counts, in `unfinished`.)
    fn pass_ended(&mut self, freed: usize) {
        self.ended_at = self.began_at;
        self.last_freed = freed;
        self.unproductive = freed == 0;
        self.lift_for &= self.wanted;
    }

    /// A pass ended unfinished (T177): it saw nothing through, so the events it began at are not covered (`garbage_possible` stays true), and it earns no lift.
    fn pass_unfinished(&mut self) {
        self.began_at = self.ended_at;
        self.unproductive = true;
        self.lift_for &= self.wanted;
    }

    /// The mark half of `sweep_step`: shade what the objects on the work list hold, up to `budget` of them. The budget left (each half a frame
    /// of its own: KT13).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::expect_used
    )] // INVARIANT: as `sweep_step`
    fn mark_some(&mut self, budget: usize) -> usize {
        let mut left = budget;
        while left > 0 {
            let Some(id) = self.mark_work.pop().or_else(|| self.next_grey(&mut left)) else {
                break;
            };
            left -= 1;
            if !self.is_alive(id) {
                continue;
            }
            let mut refs = core::mem::take(&mut self.scan);
            refs.clear();
            // (the room first: an object that holds more references than the buffer has room for cannot be followed under memory pressure, and
            // an incomplete mark frees nothing; the references are read under the object's lock)
            let followed = self
                .with_obj(id, |obj| {
                    if refs.try_reserve(obj.held_count()).is_err() {
                        return false;
                    }
                    obj.held(&mut |r| refs.push(r));
                    true
                })
                .unwrap_or(true);
            if !followed {
                self.mark_incomplete = true;
                self.scan = refs;
                continue;
            }
            for &r in &refs {
                self.shade(r);
            }
            self.scan = refs;
        }
        left
    }

    /// The next grey slot (shaded through [`Shared::shade`]), blackened, found from where the last search ended; each slot looked at costs a unit of
    /// `left`. None when there are no greys or the budget ran out first.
    fn next_grey(&mut self, left: &mut usize) -> Option<ObjId> {
        let epoch = self.shared.epoch();
        let len = self.cells.len();
        let mut lap = 0usize;
        // (at most one lap of the cells per call: a grey being shaded on another hart is counted before it is marked, and found by a later call)
        while *left > 0 && self.shared.greys() > 0 && lap < len {
            lap = lap.saturating_add(1);
            if self.grey_cursor >= len {
                self.grey_cursor = 0;
            }
            let i = self.grey_cursor as u32;
            self.grey_cursor = self.grey_cursor.saturating_add(1);
            *left = left.saturating_sub(1);
            if self.shared.blacken(i, epoch) {
                if let Some(gen) = self.cells.published(i) {
                    *left = left.saturating_add(1); // (the unit is paid by the object's own follow)
                    return Some(ObjId { index: i, gen });
                }
            }
        }
        None
    }

    /// The first slot from `from` (below `end`) that holds an object the sweep of `epoch` has not reached (a frame of its own: KT13).
    #[inline(never)]
    fn next_white(&self, from: usize, end: usize, epoch: u64) -> Option<usize> {
        (from..end).find(|&i| {
            let i = i as u32;
            self.cells.published(i).is_some() && !self.shared.reached(i, epoch)
        })
    }

    /// The freeing half of `sweep_step`: doom the unmarked objects from the cursor on, up to `left` slots. Each doomed object's destruction begins on the
    /// installed dying list (ORG1: its peer told at once, the references it held paid by the list, so nothing here needs room and the sweep is never
    /// abandoned for want of memory).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `sweep_step`
    fn free_some(&mut self, ans: &mut Answer, left: usize) {
        let end = self.cells.len().min(self.cursor.saturating_add(left));
        let epoch = self.shared.epoch();
        let mut index = self.cursor;
        while index < end {
            // (the next unmarked object, found a block at a time from where the last one was: a sweep passes every slot, and an index's
            // arithmetic per slot made the pass of a large registry several times a slice's, KT5)
            // (the published words, read with no lock: a slot is looked at under its lock only when it is to be doomed)
            let Some(next) = self.next_white(index, end, epoch) else {
                break;
            };
            index = next;
            self.swept += 1;
            self.doom_slot(ans, index as u32);
            index += 1;
        }
        self.cursor = end;
    }

    /// Destroy the object in slot `index` as the sweep does: the slot emptied in one take of its lock (its object, its charge and its generation), then its
    /// destruction begun on the installed dying list, which pays the references it held (to survivors: given back; to doomed objects: moot, their
    /// generation moved), and its peer told.
    fn doom_slot(&mut self, ans: &mut Answer, index: u32) {
        let Some((id, taken)) = self
            .at(index, |slot| {
                // (a body whose count went to 0 meanwhile is a dying object's: its destroyer's)
                if !slot.is_live() {
                    return None;
                }
                let id = ObjId {
                    index,
                    gen: slot.gen,
                };
                Some((id, take_out(slot)))
            })
            .flatten()
        else {
            return;
        };
        self.shared.infl_reset(index);
        self.destroy_doomed(ans, id, taken);
    }
}

/// A destroyed charged object's credit, given to its job at once (LGS3, OD342: the ledger takes no lock for it, so a destruction under a slot's lock or none
/// credits in place). A charged object is made only with a ledger bound (`bind_ledger`). `bracket`: where the credit is made (`bind_ledger_bracket`). A
/// frame of its own (KT13).
#[inline(never)]
fn credit_now(
    ledger: &Option<crate::job::Jobs>,
    bracket: Option<fn(&mut dyn FnMut())>,
    job: JobId,
    bytes: usize,
    record: u64,
) {
    // (the host's order oracle: the kernel's bracket enters the ledger's gate here, which no later class may be held at)
    crate::order::check_gate();
    match (ledger, bracket) {
        (Some(l), Some(b)) => b(&mut || crate::ipc::credit_one(l, (job, bytes, record))),
        (Some(l), None) => crate::ipc::credit_one(l, (job, bytes, record)),
        (None, _) => debug_assert!(false, "a charged object destroyed with no ledger bound"),
    }
}

/// `Registry::with_slot_pair` over a store of cells alone (so a caller can hold other parts of the registry while it runs): `f` gets `a`'s and `b`'s
/// slots (`None` for one that is not live), both locked, the lower index first; `a == b`'s index takes one lock.
/// `Registry::at` over the cells alone: `f` on slot `i` under its lock, whatever it holds.
pub(crate) fn at_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    i: u32,
    f: impl FnOnce(&mut Slot<T>) -> R,
) -> Option<R> {
    let mut f = Some(f);
    let mut out = None;
    cells.with(i, &mut |s| {
        if let Some(f) = f.take() {
            out = Some(f(s));
        }
    });
    out
}

/// `Registry::with_slot` over the cells alone.
pub(crate) fn with_slot_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    id: ObjId,
    f: impl FnOnce(&mut Slot<T>) -> R,
) -> Option<R> {
    at_in(cells, id.index, |s| {
        (s.gen == id.gen && s.obj.is_some()).then(|| f(s))
    })
    .flatten()
}

/// `Registry::with_binds` over the cells alone: `f` on the slot of `obj` for its list of bindings, while it lives and after it died until its slot is
/// used again.
fn with_binds_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    obj: ObjId,
    f: impl FnOnce(&mut Slot<T>) -> R,
) -> Option<R> {
    at_in(cells, obj.index, |s| {
        // (a dying object's body is in its slot, its generation already moved on)
        let mine = if s.is_live() {
            s.gen == obj.gen
        } else {
            s.gen == obj.gen.saturating_add(1)
        };
        mine.then(|| f(s))
    })
    .flatten()
}

/// `Registry::bound_remove` over the cells alone (OSP5: a hot destruction's): the binding in `slot` of `port` no longer names `obj`. One take of
/// `obj`'s lock; allocates nothing.
pub(crate) fn bound_remove_in<T: Object>(
    cells: &dyn SlotCells<T>,
    obj: ObjId,
    port: ObjId,
    slot: u32,
) {
    with_binds_in(cells, obj, |s| {
        if s.binds
            .as_mut()
            .and_then(|b| b.remove(&(port, slot)))
            .is_some()
        {
            s.watchers = s.watchers.saturating_sub(1);
        }
    });
}

/// `Registry::with_obj` over the cells alone.
pub(crate) fn with_obj_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    id: ObjId,
    f: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    at_in(cells, id.index, |s| {
        if s.gen != id.gen {
            return None;
        }
        s.obj.as_mut().map(f)
    })
    .flatten()
}

/// `Registry::with_q` over the cells alone.
pub(crate) fn with_q_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    id: ObjId,
    f: impl FnOnce(&mut T::Q) -> R,
) -> Option<R> {
    let mut f = Some(f);
    let mut out = None;
    cells.with_q_of(id, &mut |q| {
        if let Some(f) = f.take() {
            out = Some(f(q));
        }
    });
    out
}

pub(crate) fn slot_pair<T: Object, R>(
    cells: &dyn SlotCells<T>,
    a: ObjId,
    b: ObjId,
    f: impl FnOnce(Option<&mut Slot<T>>, Option<&mut Slot<T>>) -> R,
) -> R {
    fn live<T>(s: &mut Slot<T>, id: ObjId) -> Option<&mut Slot<T>> {
        (s.gen == id.gen && s.obj.is_some()).then_some(s)
    }
    let mut f = Some(f);
    let mut out = None;
    let n = cells.len();
    let (in_a, in_b) = ((a.index as usize) < n, (b.index as usize) < n);
    if in_a && in_b && a.index == b.index {
        cells.with(a.index, &mut |s| {
            if let Some(f) = f.take() {
                out = Some(if s.gen == a.gen && s.obj.is_some() {
                    f(Some(s), None)
                } else if s.gen == b.gen && s.obj.is_some() {
                    f(None, Some(s))
                } else {
                    f(None, None)
                });
            }
        });
    } else if in_a && in_b {
        let (lo, hi) = if a.index < b.index {
            (a.index, b.index)
        } else {
            (b.index, a.index)
        };
        cells.with2(lo, hi, &mut |x, y| {
            if let Some(f) = f.take() {
                let (sa, sb) = if a.index < b.index { (x, y) } else { (y, x) };
                out = Some(f(live(sa, a), live(sb, b)));
            }
        });
    } else if in_a || in_b {
        // (one id names a slot never made: it is not live)
        let one = if in_a { a } else { b };
        cells.with(one.index, &mut |s| {
            if let Some(f) = f.take() {
                let l = live(s, one);
                out = Some(if in_a { f(l, None) } else { f(None, l) });
            }
        });
    }
    match (out, f.take()) {
        (Some(r), _) => r,
        (None, Some(f)) => f(None, None),
        // (not reached: `out` is set by the closure that took `f`)
        (None, None) => f_taken_without_result(),
    }
}

/// What [`release_hot`] did with a reference.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HotRelease {
    /// The reference went and its object lives on (KSC6: noted as an event that can make garbage).
    Dropped,
    /// The last reference went and the object was destroyed, here (what went is in the caller's `out`).
    Destroyed,
    /// The full path's: nothing changed, and the reference is still the caller's (to hand to the full path, `Answer::push_release`).
    Cold,
}

/// An object [`release_hot`] destroyed: its body and what it kept under its second lock, to be dropped by the caller **after its locks** (a body's
/// queue, a port's slab: freeing is not done under a lock, K6), and the credit its job is owed (`(job, bytes, record)`, as `Registry::credit_now`
/// takes it), which the caller applies to the ledger after its locks (`ipc::apply_credit`), not left owed.
pub struct Destroyed<T: Object> {
    pub id: ObjId,
    pub body: T,
    pub q: T::Q,
    pub credit: Option<(JobId, usize, u64)>,
}

/// What the first take of [`release_hot`] found.
enum FirstTake<T> {
    Dropped,
    Cold,
    Peer(ObjId),
    Taken(Taken<T>),
}

/// An object taken out of its slot by a destruction: the body, its job, whether the slot is retired (CNT1) and the slot's new generation.
pub(crate) type Taken<T> = (T, Option<JobId>, bool, u64);

/// The object of slot `s` taken out (its last reference gone): the generation moves on; a slot at `GEN_LAST` is retired (CNT1). Under the slot's lock.
#[allow(clippy::expect_used)] // INVARIANT: the callers checked the slot holds an object
pub(crate) fn take_out<T: Object>(s: &mut Slot<T>) -> Taken<T> {
    s.refs = 0;
    let obj = s.obj.take().expect("a live slot");
    let job = s.job.take();
    let retire = s.gen >= GEN_LAST;
    s.gen = s.gen.saturating_add(1);
    (obj, job, retire, s.gen)
}

/// May `o` be destroyed with no `&mut Registry` (OSP5)? Its kind says so (`Object::hot_destroyable`), it holds no references (a channel's queued handles:
/// releasing them is a cascade, the full path's bounded release), it is not watched for its peer's close (KSC4: the watch's log is the registry's), it is
/// not tracked, and a timer has the queues to leave (`View::timers`).
fn hot_ok<T: Object>(o: &T, queues: bool) -> bool {
    o.hot_destroyable()
        && o.held_count() == 0
        && o.close_watch().is_none()
        && o.track_key().is_none()
        && (o.timer().is_none() || queues)
}

/// Drop the reference to `id` the caller holds (a closed handle's) with no `&mut Registry` (OSP5: `handle_close` with no `OBJ0`), as `Registry::release_step`
/// does for one reference, over the view `v`:
/// * more references: the count goes down, one take of the slot's lock, and the drop is noted (KSC6);
/// * the last reference of an object [`hot_ok`] admits: it is destroyed here. An object with no peer is taken out in the first take. One with a peer
///   (a channel's or a socket's end) is taken out **in one take of the pair's locks**, in which the survivor is told (`Object::peer_destroyed`) and its
///   word and observers settled (PEER_CLOSED reaches its waiters in that take, as `Registry::peer_gone` does); the survivor watched for this close
///   (KSC4) makes it the full path's, so the watch's log entry is made where the log is. Then, as `release_step`: the slot published not live, a port's
///   queue taken out, the observers drained and the bindings told (`View::destroyed`), the bindings the object made forgotten by the objects they name,
///   the port count, the slot retired and the live count lowered (`Shared::release_slot`), the meter lowered, and a timer out of its queue;
/// * anything else (another kind, queued handles, a close watch): [`HotRelease::Cold`], nothing changed.
///
/// No lock is taken under another but the pair's (ascending) and, under a slot's lock, what the observers' cascade takes (a port's `PORTQ`). Nothing is
/// allocated; what goes is returned to be dropped after the caller's locks.
///
/// What a destruction leaves is written to `out` (passed in so that no frame on the way holds a body: KT13).
pub fn release_hot<T: Object>(
    v: &mut crate::observe::View<'_, T>,
    id: ObjId,
    out: &mut Option<Destroyed<T>>,
) -> HotRelease {
    let cells = v.cells();
    let queues = v.timers().queues().is_some();
    let first = with_slot_in(cells, id, |s| {
        if s.refs > 1 {
            s.refs = s.refs.saturating_sub(1);
            return FirstTake::Dropped;
        }
        let Some(o) = s.obj.as_ref() else {
            return FirstTake::Cold;
        };
        if !hot_ok(o, queues) {
            return FirstTake::Cold;
        }
        match o.peer() {
            Some(p) if p != id => FirstTake::Peer(p),
            _ => FirstTake::Taken(take_out(s)),
        }
    })
    .unwrap_or(FirstTake::Cold);
    let taken = match first {
        FirstTake::Dropped => {
            v.shared().note_drop();
            return HotRelease::Dropped;
        }
        FirstTake::Cold => return HotRelease::Cold,
        FirstTake::Taken(t) => t,
        FirstTake::Peer(p) => match take_with_peer(v, id, p, queues) {
            Some(FirstTake::Taken(t)) => t,
            Some(FirstTake::Dropped) => {
                v.shared().note_drop();
                return HotRelease::Dropped;
            }
            _ => return HotRelease::Cold,
        },
    };
    destroy_taken(v, id, taken, out);
    HotRelease::Destroyed
}

/// The second take of [`release_hot`] for an end with a peer: the pair's locks, the count and the conditions looked at again (another reference may
/// have come meanwhile, a duplicate; a watch armed), the end taken out and the survivor told, settled in the same take. A frame of its own (KT13).
#[inline(never)]
fn take_with_peer<T: Object>(
    v: &mut crate::observe::View<'_, T>,
    id: ObjId,
    peer: ObjId,
    queues: bool,
) -> Option<FirstTake<T>> {
    use crate::observe::Settled;
    let no = |out| Settled {
        out,
        changed: false,
        asserted: 0,
        arrived: None,
    };
    v.with_pair_settled(id, Some(peer), |_, a, b| {
        if a.refs > 1 {
            a.refs = a.refs.saturating_sub(1);
            return no(FirstTake::Dropped);
        }
        if !a.obj.as_ref().is_some_and(|o| hot_ok(o, queues)) {
            return no(FirstTake::Cold);
        }
        // (the survivor watched for this close (KSC4): its log entry is the registry's, so the full path destroys the end)
        let survivor = b.and_then(|b| b.obj.as_mut());
        if survivor.as_ref().is_some_and(|o| o.close_watch().is_some()) {
            return no(FirstTake::Cold);
        }
        let taken = take_out(a);
        if let Some(o) = survivor {
            o.peer_destroyed();
        }
        Settled {
            out: FirstTake::Taken(taken),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    })
}

/// The rest of a hot destruction once the object is out of its slot (`release_step`'s order). A frame of its own (KT13: a body is large).
#[inline(never)]
fn destroy_taken<T: Object>(
    v: &mut crate::observe::View<'_, T>,
    id: ObjId,
    (obj, job, retire, gen): Taken<T>,
    out: &mut Option<Destroyed<T>>,
) {
    let shared = v.shared();
    let cells = v.cells();
    cells.publish(id.index, gen, false);
    let port = obj.is_port();
    let mut q = T::Q::default();
    if port {
        // (the stamp is cleared in the take that empties it: no later user of the second lock reaches a destroyed port's state)
        cells.with_qcell(id.index, &mut |c| q = c.close());
    }
    v.destroyed(id, Some(&mut q));
    T::q_for_each_watched(&q, &mut |o, slot| bound_remove_in(cells, o, id, slot));
    if port {
        shared.obs_counters().port_gone();
    }
    let credit = job.map(|j| {
        (
            j,
            obj.charged_bytes().saturating_add(T::q_charged(&q)),
            obj.record_bytes(),
        )
    });
    shared.release_slot(id.index, retire);
    shared.meter_sub(obj.meter().saturating_add(T::q_meter(&q)));
    obj.for_each_watched(&mut |o, slot| bound_remove_in(cells, o, id, slot));
    // (OF1: a timer leaves its hart's queue with its object, so no expiry names a destroyed object; it is on the monotonic clock, `hot_destroyable`)
    if let (Some(t), Some(qs)) = (obj.timer(), v.timers().queues()) {
        t.destroy(qs, id);
    }
    *out = Some(Destroyed {
        id,
        body: obj,
        q,
        credit,
    });
}

/// The registry with the answer its section collects in (ORG1, LA3 K22): what a call over the registry holds. The registry keeps no answer of its own; the
/// holder of `OBJ0` brings the section's ([`Section`]), a converted call its own. The methods that settle or destroy (and so wake, note a removed handle or
/// owe a reference) are this type's; the rest are the registry's, reached by deref.
pub struct ObjsCx<'a, T: Object> {
    pub(crate) reg: &'a mut Registry<T>,
    pub(crate) sec: &'a mut crate::observe::Section,
}

impl<'a, T: Object> ObjsCx<'a, T> {
    /// The registry, shared (what the read-only calls take: no further borrow of the answer).
    pub fn registry(&self) -> &Registry<T> {
        self.reg
    }

    /// A registry over a section's answer.
    pub fn new(reg: &'a mut Registry<T>, sec: &'a mut crate::observe::Section) -> Self {
        ObjsCx { reg, sec }
    }

    /// The same registry and answer, for a shorter borrow (what a context struct holding a `Kobjs` by value is built from).
    pub fn reborrow(&mut self) -> ObjsCx<'_, T> {
        ObjsCx {
            reg: &mut *self.reg,
            sec: &mut *self.sec,
        }
    }

    /// The registry, and the answer apart from it (split borrows).
    pub fn parts(&mut self) -> (&mut Registry<T>, &mut Answer) {
        (&mut *self.reg, &mut self.sec.ans)
    }

    /// The section's answer.
    pub fn answer(&mut self) -> &mut Answer {
        &mut self.sec.ans
    }

    /// A handle to `obj` was removed (`table` is the table's identity, `handle` the value it had): the observers registered through it are woken, and if some
    /// port binds the object the removal is noted **in the section's answer** (ORG1, K7: no list of the registry's), for the call's end to end the bindings made
    /// through it (`ipc::end_bindings_made_through`, L21c). Never fails: a note that cannot be made leaves a binding that outlives its handle (T61's old
    /// behaviour), not a failure of the close.
    pub fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        self.view().handle_gone(obj, table, handle);
    }

    /// Has a handle been removed whose bindings have not ended yet? The section's end ends them before the lock is let go.
    pub fn gone_pending(&self) -> bool {
        !self.sec.ans.gone().is_empty()
    }

    /// The handles removed since the last call (oldest first), for ending the bindings made through them: those noted in the section's answer.
    pub fn take_gone(&mut self) -> ChunkVec<(ObjId, u64, u64)> {
        self.sec.ans.take_gone()
    }

    /// Give the notes' buffer back after the bindings ended (the section keeps its room).
    pub fn put_gone(&mut self, notes: ChunkVec<(ObjId, u64, u64)>) {
        self.sec.ans.put_gone(notes);
    }

    /// Drop a reference; destroy the object, and whatever that frees in turn, when it was the last (ORG1: on the **installed dying list**, the call's own,
    /// [`Registry::install_dying`]; a body that needs the owner's cleanup waits on it for its payer, `dying_step`).
    pub fn release(&mut self, id: ObjId) {
        self.reg.release_with(&mut self.sec.ans, id)
    }

    /// Drop a reference and pay nothing: the object's destruction begins if it was the last, and everything it frees waits on the installed dying list for its
    /// payer (ORG1: `HandleTable::close`, a hot call's references the full path gives back).
    pub fn release_later(&mut self, id: ObjId) {
        self.reg.release_later_with(&mut self.sec.ans, id)
    }

    /// `release`, but pays no more than `budget` units; what is left stays on the installed dying list for `release_step` (T206). True when nothing is
    /// left to pay.
    pub fn release_bounded(&mut self, id: ObjId, budget: usize) -> bool {
        self.reg.release_bounded_with(&mut self.sec.ans, id, budget)
    }

    /// Pay up to `budget` units of the installed dying list (see `release_bounded`). True when nothing is left to pay.
    pub fn release_step(&mut self, budget: usize) -> bool {
        self.reg.release_step_with(&mut self.sec.ans, budget)
    }

    /// One slice of the call's payment (ORG1): see [`Registry::dying_step_with`]. The payer runs the cleanup with **no lock held** and steps again until
    /// [`crate::dying::StepOut::more`] is false.
    pub fn dying_step(&mut self, budget: usize, out: &mut Option<T>) -> crate::dying::StepOut {
        self.reg.dying_step_with(&mut self.sec.ans, budget, out)
    }

    /// One step of a pass over the registry (ORG1: its doomed objects' destruction is begun on the installed list, the answer is the section's).
    pub fn sweep_step(&mut self, budget: usize) -> SweepStep {
        self.reg.sweep_step_with(&mut self.sec.ans, budget)
    }

    /// An in-flight pass dooms the candidate at `index` (`collect::Pass::step`).
    pub(crate) fn doom_candidate(&mut self, index: u32, epoch: u64) -> Option<()> {
        self.reg.doom_candidate(&mut self.sec.ans, index, epoch)
    }

    /// The host's stand-in for the payer, one body at a time and allocating nothing (the allocation-failure sweeps run the cleanup armed): pay the installed
    /// dying list until a body that waits for its owner's cleanup comes out, or the list is empty.
    pub fn take_cleanup(&mut self) -> Option<T> {
        loop {
            let mut one = None;
            let step = self.dying_step(RELEASE_UNITS, &mut one);
            if one.is_some() {
                return one;
            }
            if !step.more {
                return None;
            }
        }
    }

    /// The host's stand-in for the payer: pay the installed dying list to the end and hand back every body that waits for its owner's cleanup (the kernel's
    /// `pay_dying` does each of them with no lock held). Allocates for the answer: tests and host worlds only.
    pub fn take_cleanups(&mut self) -> ChunkVec<T> {
        let mut out = ChunkVec::new();
        loop {
            let mut one = None;
            let step = self.dying_step(RELEASE_UNITS, &mut one);
            if let Some(o) = one {
                out.push(o);
            }
            if !step.more {
                break;
            }
        }
        out
    }

    /// Destroy every object that is not reachable from `roots` by following held
    /// references, and return how many that was. This is how cycles are reclaimed.
    /// `roots` must list every object that something outside the registry (a handle
    /// table) still refers to: **an omitted root is destroyed even though a handle to it
    /// exists** (the handle then fails with BAD_HANDLE, never with a wrong object). The
    /// caller passes the objects of *all* handle tables. Runs the whole sweep at once (the
    /// slices of `sweep_begin` and `sweep_step`, back to back).
    pub fn sweep(&mut self, roots: &[ObjId]) -> usize {
        // (a sweep already running was started with an older set of roots: finish it, then sweep again with these; an in-flight collector's pass, OSP6,
        // is its owner's to finish: no sweep runs beside it)
        while matches!(self.reg.shared.phase(), Phase::Marking | Phase::Freeing) {
            self.sweep_step(usize::MAX);
        }
        if !self.sweep_begin(roots) {
            return 0;
        }
        loop {
            if let SweepStep::Done(n) = self.sweep_step(usize::MAX) {
                return n;
            }
        }
    }

    /// The binding in `slot` of `port` names `obj` (with the room `bound_reserve` made) and is told `obj`'s signals, the bits set now asserted: one take
    /// of `obj`'s lock (and its peer's), its list, its count and the port's `PORTQ` under it (`View::tell_bound`: a hot mutation of `obj` on another
    /// hart is never between the look at its word and the list's join). A port destroyed meanwhile is joined to nothing.
    pub fn bound_add(
        &mut self,
        obj: ObjId,
        port: ObjId,
        slot: u32,
        still: impl FnOnce(&mut T::Q) -> bool,
    ) {
        self.view().bound_add(obj, port, slot, still);
    }
}

impl<'a, T: Object> core::ops::Deref for ObjsCx<'a, T> {
    type Target = Registry<T>;
    fn deref(&self) -> &Registry<T> {
        self.reg
    }
}

impl<'a, T: Object> core::ops::DerefMut for ObjsCx<'a, T> {
    fn deref_mut(&mut self) -> &mut Registry<T> {
        self.reg
    }
}

/// A registry with its section answer, owned together: what a holder of `OBJ0` keeps (the kernel's user state) and what a host test's world is (ORG1, K22). It
/// observes from the start (WOB2). [`Owned::cx`] is the registry with the answer, for the calls.
pub struct Owned<T: Object> {
    pub reg: Registry<T>,
    pub sec: crate::observe::Section,
}

impl<T: Object> Owned<T> {
    /// A registry (`Registry::new`) and a section answer with its room made, observing. A failure to get the first room is a failure to start (boot, the tests).
    #[cfg(feature = "std-cells")]
    #[allow(clippy::panic)] // INVARIANT: as `Registry::prealloc`
    pub fn new() -> Self {
        Owned::with(Registry::new())
    }

    /// `reg` with a section answer, observing.
    #[allow(clippy::panic)] // INVARIANT: as `Registry::prealloc`
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the one registry is made once, at boot)
    pub fn with(reg: Registry<T>) -> Self {
        let mut o = Owned {
            reg,
            sec: crate::observe::Section::new(),
        };
        if o.cx().obs_enable().is_err() {
            panic!("the object registry's first room");
        }
        o
    }

    /// The registry over the section's answer.
    pub fn cx(&mut self) -> ObjsCx<'_, T> {
        ObjsCx::new(&mut self.reg, &mut self.sec)
    }
}

#[cfg(feature = "std-cells")]
impl<T: Object> Default for Owned<T> {
    fn default() -> Self {
        Owned::new()
    }
}
