//! The kernel object registry: reference-counted objects with generation-checked ids.
//!
//! Every handle, and every handle in flight inside a channel message, holds one
//! reference to its object. When the last reference is released the object is
//! destroyed: the references it held are released in turn (iteratively, with a
//! worklist, so a deeply nested chain cannot overflow the kernel stack), and its
//! peer, if any, is told it is gone. Reference counting cannot free a *cycle* of
//! objects that hold each other (two channel endpoints queued in each other's
//! channels, with no handle to either); [`crate::sweep::Sweep`] frees those by
//! reachability from a set of roots (decision OD37).

use crate::chunkvec::ChunkVec;
use crate::job::JobId;
use crate::observe::Answer;
use core::sync::atomic::{
    AtomicBool, AtomicU64, AtomicU8, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
};
use falloc::Reserved;

/// The object count above which `needs_sweep` is true until the first sweep.
pub(crate) const SWEEP_MIN: usize = 256;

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
    /// The two were paired by the peer hint ([`Shared::peer_hint`]), not read under a lock: the take that uses them checks that they name each other.
    hinted: bool,
}

impl PairTo {
    /// The operation from `from` to `to` (two objects).
    pub fn new(from: ObjId, to: ObjId) -> PairTo {
        PairTo {
            pair: ObjPair::new(from, to),
            to,
            hinted: false,
        }
    }

    /// The operation from `from` to the object its peer hint names.
    pub fn hinted(from: ObjId, to: ObjId) -> PairTo {
        PairTo {
            hinted: true,
            ..PairTo::new(from, to)
        }
    }

    /// Was the pair made from the hint?
    pub fn from_hint(&self) -> bool {
        self.hinted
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
    /// The least id in the order of the derive (a bound for a range over ids, never a live object's).
    pub const MIN: ObjId = ObjId { index: 0, gen: 0 };
    /// The greatest id in that order.
    pub const MAX: ObjId = ObjId {
        index: u32::MAX,
        gen: u64::MAX,
    };

    /// An id that names no object ever (no slot has the last index): a placeholder in a batch's array.
    pub const NONE: ObjId = ObjId {
        index: u32::MAX,
        gen: u64::MAX,
    };

    /// The id from its two parts (the published copy of a handle table's slot keeps them in atomic words, OSP3).
    pub(crate) fn from_parts(index: u32, gen: u64) -> ObjId {
        ObjId { index, gen }
    }

    /// The host models' own ids (a port that is in no registry).
    #[cfg(feature = "std-cells")]
    pub fn for_model(index: u32, gen: u64) -> ObjId {
        ObjId { index, gen }
    }

    pub fn index(self) -> u32 {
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

/// The slot cells as the gates of their ports.
struct CellGates<T: Object>(alloc::sync::Arc<dyn SlotCells<T>>);

impl<T: Object> crate::portwait::PortGates for CellGates<T> {
    fn with_gate(&self, index: u32, f: &mut dyn FnMut(&crate::portwait::PortGate)) {
        self.0.aux(index, &mut |a| f(&a.port));
    }
}

/// The flag in a wait's or binding's `need` (D32: the count in the low 32 bits) that caps the count at the end's own low-water mark: the threshold is `min(n, mark)`. The end's READABLE
/// is `fill >= mark` (the word), so a capped count is reached when `fill >= n` or the word shows READABLE.
pub const CAPPED: u64 = 1 << 32;

/// What an object shows the waiters and bindings that watch it (D32): its **signal word** and its **fill**, derived in the same take of its lock (and its peer's) and stored
/// together. A waiter or a binding with no byte count looks at the word alone; one with a count `min` looks at the word with its READABLE decided by the fill
/// ([`Shown::for_min`]): "at least `min` bytes are queued, or the stream has ended, or the peer can add no more".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Shown {
    pub word: u32,
    pub fill: u32,
}

/// What a mutation asserted of an object, as its bindings are told (WOB3, D32): `bits` are the signals it wrote to 1 that the object's word shows (a rise or an assertion
/// that is up: what an EDGE binding with no count accumulates); `raw` the bits the mutation wrote to 1 whether or not the word shows them (a write below the end's low-water mark
/// asserts READABLE and the word does not show it: a binding with a byte count, which is not the end's mark's, hears it); and the fill before the mutation, so that a count's
/// threshold crossed with no write (the stream ended, a read put back) is heard too.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Asserted {
    pub bits: u32,
    pub raw: u32,
    pub prev_fill: u32,
    /// The word the object showed before the mutation (a capped count: its READABLE before, the end's own, is part of what the count was before).
    pub prev_word: u32,
}

impl Asserted {
    /// Nothing asserted (and no fill known before: nothing crossed).
    pub const NONE: Asserted = Asserted {
        bits: 0,
        raw: 0,
        prev_fill: u32::MAX,
        prev_word: u32::MAX,
    };

    /// Only `bits`, as the word shows them (the objects that carry no count).
    pub const fn bits(bits: u32) -> Asserted {
        Asserted {
            bits,
            raw: bits,
            prev_fill: u32::MAX,
            prev_word: u32::MAX,
        }
    }

    /// Everything the object shows is asserted, as a new EDGE binding is told what is up when it is made.
    pub const fn all_up(shown: Shown) -> Asserted {
        Asserted {
            bits: shown.word,
            raw: shown.word | abi::signals::READABLE,
            prev_fill: 0,
            prev_word: 0,
        }
    }

    /// What an EDGE binding that asks for `min` bytes (0: none) hears of this mutation, given what the object shows now: the bits of the word, with READABLE decided by the
    /// count: asserted when the count is reached **and** a write asserted READABLE or the count was not reached before.
    pub fn heard_with(self, shown: Shown, need: u64) -> u32 {
        if need == 0 {
            return self.bits;
        }
        let min = need as u32;
        let up = shown.for_min(need) & abi::signals::READABLE != 0;
        // (a capped count was already reached before when the end's own READABLE was up)
        let was_up = self.prev_fill >= min
            || (need & CAPPED != 0 && self.prev_word & abi::signals::READABLE != 0);
        let crossed = self.raw & abi::signals::READABLE != 0 || !was_up;
        (self.bits & !abi::signals::READABLE)
            | if up && crossed {
                abi::signals::READABLE
            } else {
                0
            }
    }
}

impl Shown {
    /// The word as a waiter that asks for `min` bytes sees it (0: no count, the word as it is). Only READABLE depends on the count: the other bits are the object's.
    /// The negative control `fault-wait-threshold-strict` takes the count as passed, not reached.
    pub fn for_min(self, need: u64) -> u32 {
        if need == 0 {
            return self.word;
        }
        let min = need as u32;
        let reached = if cfg!(feature = "fault-wait-threshold-strict") {
            self.fill > min
        } else {
            self.fill >= min
        };
        // (capped: the count is `min(n, the end's mark)`; the fill reaches the mark exactly when the end's own READABLE is up, so no mark need be known here)
        let reached = reached || (need & CAPPED != 0 && self.word & abi::signals::READABLE != 0);
        (self.word & !abi::signals::READABLE) | if reached { abi::signals::READABLE } else { 0 }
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
    /// How many references [`Object::held_slice`] from `from` gives at most: what a reader reserves room for before it takes the object's lock, so that nothing is
    /// allocated under it (the first slice of a channel also gives the replies staged in its call records, all of them; a later slice at most a slice's worth).
    fn held_slice_count(&self, from: Option<u64>) -> usize {
        if from.is_none() {
            self.held_count()
        } else {
            0
        }
    }
    /// `held`, in a slice (IPK4): the collector and the sweep read a queue a few messages a unit, never the whole of it under one lock. `from` is where the last slice
    /// stopped (`None`: the first slice), the references of at most [`HELD_SLICE_MSGS`] messages (and about [`HELD_SLICE_REFS`] references) are given to `out`, and
    /// the answer is `(messages looked at, where the next slice resumes)`, `None` when the object has no more. A channel's slice goes through the messages that carry
    /// handles only, by serial; a message that came into the queue after the pass began is shaded at its send, and one taken out at its read, so what a slice does not
    /// see is not lost (INVARIANTS SW1, IF1). The default is `held` whole (an object that has no queue).
    fn held_slice(&self, from: Option<u64>, out: &mut dyn FnMut(ObjId)) -> (usize, Option<u64>) {
        if from.is_none() {
            self.held(out);
        }
        (0, None)
    }
    /// Take up to `out.len()` of the references this object holds out of its body (ORG1: a destroyed object's, paid a few at a time by its destroyer's dying list,
    /// [`crate::dying::Dying`]): each is written to `out`, and no longer held by the body (`held`, `held_count` do not show it). Returns how many; 0 when the body
    /// holds none. Never changes what `charged_bytes` and `record_bytes` say: the destruction counted those when it began.
    fn take_held(&mut self, _out: &mut [ObjId]) -> usize {
        0
    }
    /// The work a destroyed body still has to do besides its references, in units of [`Object::shed`] (a channel's queued messages beyond what one drop frees
    /// at once: KLIM6): 0 when dropping the body is bounded work. A body with some leaves the full path's inline drop for the dying list's slices.
    fn shell_units(&self) -> usize {
        0
    }
    /// Free up to `max` of the units `shell_units` counts, from the destroyed body (no lock the body's slot's, no allocation); true while any remain. Never
    /// changes what `charged_bytes` and `record_bytes` say.
    fn shed(&mut self, _max: usize) -> bool {
        false
    }
    /// The object this one is paired with, if any (a channel's other end). A peer
    /// reference is *weak*: it does not keep the peer alive.
    fn peer(&self) -> Option<ObjId> {
        None
    }
    /// Called when the peer has been destroyed.
    /// `lent`: the survivor has a message out with a one-section read (`Shared::lent_wanted`, which also arms the settle that ends the last of them: NR8).
    fn peer_destroyed(&mut self, _lent: bool) {}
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
    fn binding_signals(
        &mut self,
        _slot: u32,
        _signals: Option<Shown>,
        _asserted: Asserted,
    ) -> bool {
        false
    }
    /// The signal word this object shows, from its own state and its peer's (if it has one and it is live) (WOB1: what the stored word of an observing
    /// registry is kept equal to; a timer's signal is in its own body, OSP4). The default shows none.
    fn signal_word(&self, _peer: Option<&Self>) -> u32 {
        0
    }
    /// The object's **fill** (D32): the count a waiter's own threshold is compared with, from the object's own state and its peer's, derived with the signal word in the same
    /// take. A socket end's is the bytes a read can take now (`usize::MAX`, here `u32::MAX`, when what is queued is all there will be): a waiter that asks for `n` bytes is told
    /// READABLE exactly when the fill is at least `n` ([`Shown::for_min`]). The default is 0: no other kind carries a count.
    fn fill(&self, _peer: Option<&Self>) -> u32 {
        0
    }
    /// The calls made from this object (a channel end's, `kcore::observe::CallMap`: a record for each live call, kept in the end's body, under its lock; CALL2). None
    /// for any other kind.
    fn call_map(&mut self) -> Option<&mut crate::observe::CallMap> {
        None
    }
    /// `call_map`, to read.
    fn call_map_ref(&self) -> Option<&crate::observe::CallMap> {
        None
    }
    /// What the object keeps under its second lock (a port's ready list, OSP4): its waiters and their stored word, when it keeps them there (`None`:
    /// they are in the slot). A registry asks only of an object that `is_port`.
    fn q_list(_q: &mut Self::Q) -> Option<(&mut crate::obsrec::ObsList, &mut u32)> {
        None
    }
    /// What the port rule reads of what `Q` keeps (a port's ready items, limit and waiters, IPF2), when the object is a port.
    fn q_port(_q: &mut Self::Q) -> Option<crate::observe::PortRule<'_>> {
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
        _signals: Option<Shown>,
        _asserted: Asserted,
    ) -> bool {
        false
    }
    /// Does the binding in `slot` of what `Q` keeps carry a byte count (D32)? Asked when it joins its object's list, to count the objects' bindings that need a change of
    /// the fill told.
    fn q_binding_counted(_q: &Self::Q, _slot: u32) -> bool {
        false
    }
    /// `for_each_watched` of what `Q` keeps.
    fn q_for_each_watched(_q: &Self::Q, _f: &mut dyn FnMut(ObjId, u32)) {}
    /// How many slots of work what `Q` keeps holds to free (a port's slab): a destruction that finds more than it frees inline keeps the body for the dying list's slices
    /// (`adopt_q`, `take_watched`, IPK4).
    fn q_units(_q: &Self::Q) -> usize {
        0
    }
    /// A destroyed body takes over what a big `Q` still holds (a port's slots), to free it in slices: true when it did, and `q` holds it no more. `id` is the object's own.
    fn adopt_q(&mut self, _id: ObjId, _q: &mut Self::Q) -> bool {
        false
    }
    /// Free up to `out.len()` slots of what `adopt_q` took, and say which bound objects those slots watched: `(object, this body's id, the slot)` in `out`. `(slots
    /// freed, entries written)`; `(0, 0)` when nothing is left. The caller removes the entries from the objects' lists (`bound_remove_in`) with no lock held.
    fn take_watched(&mut self, _out: &mut [(ObjId, ObjId, u32)]) -> (usize, usize) {
        (0, 0)
    }
    /// `charged_bytes` of what `Q` keeps.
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
    /// The bytes of kernel memory this object holds on behalf of its user (queued data), charged to the object's job as `IpcBytes` (what each record really
    /// takes of the heap, IPK4: there is no system-wide count of them) and credited with the object.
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
    /// The clock's cell this object owns, if it is a clock (CLK1): retired with the object (a kind that answers is not `hot_destroyable`).
    fn clock_cell(&self) -> Option<crate::wallclock::ClockRef> {
        None
    }
    /// May the object's destruction run with no `&mut Registry` (OSP5, [`release_hot`]): its kind has nothing for the full path to do when it goes (no
    /// teardown of the owner's, no CPU-clock list, no tracking). The default is no. Whether it holds references (queued handles) or is watched
    /// (KSC4) is asked apart, on every kind.
    fn hot_destroyable(&self) -> bool {
        false
    }
}

/// An object's list of the port bindings that name it (`Slot::binds`): (port, the binding's slot in the port), ordered; the value is whether the binding carries a byte count (D32: `Slot::thr` counts those).
pub(crate) type Binds = crate::fbox::FBox<crate::fmap::FMap<(ObjId, u32), bool>>;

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
    /// The stored fill, kept equal to what `Object::fill` derives together with `sig` (D32): what a waiter's byte count is compared with under this lock.
    pub(crate) fill: u32,
    /// How many bindings with a byte count are joined to `binds` (D32; exact: the value of each `binds` entry says whether it is one): while it is not 0 a change of the fill alone is
    /// told to the bindings (a count's threshold can be crossed with no bit changing).
    pub(crate) thr: u32,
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
            fill: 0,
            thr: 0,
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
/// destruction takes it out, both under the lock, so a user of the second lock checks liveness under the lock it works under: with no global lock, a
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
/// * `gc`: the pass's count of a candidate's references not yet seen to come from another candidate (trial deletion's);
/// * `peer`: a **hint**, the slot index of a channel end's peer, set when the pair is made (IPF1: a call or a write finds the two locks to take with
///   no take of the end's own first). A hint and nothing more: whoever uses it checks under the pair's locks that the two name each other, so a stale
///   one (a slot used again) is refused, never believed.
/// * `port`: the running count and hints of a port with a concurrency limit (IPF2), tagged with the port's generation.
/// * `lent`: how many messages of this channel end's queue are **out with a read that may put them back** (IPF1: `ipc::hot::OnceRead`), a bit saying
///   that a message with handles was ever queued ([`Shared::carries`]), and the low bits of the object's generation above them, so that a slot used
///   again starts at none. Raised under the end's lock, lowered under it (a put
///   back) or with no lock (the read's end). Every push into the queue leaves room for this many, and a read of a closed peer's end that finds nothing
///   answers SHOULD_WAIT, not PEER_CLOSED, while it is not zero.
pub struct Aux {
    pub(crate) infl: crate::sync::AtomicU32,
    pub(crate) ilink: crate::sync::AtomicU32,
    pub(crate) glink: crate::sync::AtomicU32,
    pub(crate) gc: crate::sync::AtomicU32,
    /// `dlink`: the next slot on a call's dying list ([`crate::dying::Dying`], ORG1): written and read only by the call that owns the list, while the slot's
    /// object is dying (the slot is on no free list then).
    pub(crate) dlink: crate::sync::AtomicU32,
    pub(crate) peer: crate::sync::AtomicU32,
    pub(crate) lent: crate::sync::AtomicU64,
    /// AVR1 (the pager's request channel's **flush mark**): on the user end of a pager's channel, the pager to flush when a read takes a message from this end
    /// (its slot plus one, with the low 32 bits of the end's generation above them; 0: no mark). Set under the pager's `OBJ` by whoever leaves a request unsent
    /// (`Shared::flush_mark_set`), taken with no lock by the read that makes room (`Shared::flush_mark_take`: one load when there is none).
    pub(crate) flush: crate::sync::AtomicU64,
    /// AVR1: the next pager slot on the stack of pagers whose request channel lost its reader (`Shared::pager_dead_note`): 0 when not on it, else the next
    /// slot's index plus 2 (1 is the bottom). The slot is a pager's.
    pub(crate) plink: crate::sync::AtomicU32,
    /// IPF2: the words of the port in the slot that the scheduler's hook reads and changes with no lock ([`crate::portwait::PortGate`]).
    pub(crate) port: crate::portwait::PortGate,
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
            peer: crate::sync::AtomicU32::new(NIL),
            lent: crate::sync::AtomicU64::new(0),
            flush: crate::sync::AtomicU64::new(0),
            plink: crate::sync::AtomicU32::new(0),
            port: crate::portwait::PortGate::new(),
        }
    }
}

impl Default for Aux {
    fn default() -> Self {
        Aux::new()
    }
}

/// `Aux::lent`: the count's bits, the `carries` bit, and the generation's above them.
const LENT_BITS: u32 = 24;
const LENT_CARRIES: u64 = 1 << (LENT_BITS - 1);
/// A read was told SHOULD_WAIT on a closed peer's end only because of the lent ([`Shared::lent_wanted`]).
const LENT_WANTED: u64 = 1 << (LENT_BITS - 2);
const LENT_COUNT: u64 = LENT_WANTED - 1;
const LENT_GEN: u64 = (1 << (64 - LENT_BITS)) - 1;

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
/// paths, on the full path: the object marked black and put on the marker's list) or a view over a caller's answer (`kcore::observe::View`: the object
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
    ///
    /// **IPK4 (OD406 (3)):** at most [`abi::limits::MAX_BINDINGS_PER_OBJECT`] bindings of the object, those joined and those reserved (QUOTA past it): the bound on the work
    /// of one wake of the object, which tells every binding in one hold.
    pub fn bound_reserve(&self, obj: ObjId) -> Result<(), abi::status::Status> {
        use abi::status::Status;
        with_slot_in(&*self.cells, obj, |s| {
            if s.binds.is_none() {
                s.binds = Some(
                    crate::fbox::FBox::try_new(crate::fmap::FMap::new())
                        .map_err(|_| Status::NoMemory)?,
                );
            }
            let want = s.bind_reserved.saturating_add(1);
            let b = s.binds.as_mut().ok_or(Status::NoMemory)?;
            if b.len().saturating_add(want as usize) > abi::limits::MAX_BINDINGS_PER_OBJECT {
                return Err(Status::Quota);
            }
            if b.reserve(want as usize).is_err() {
                // (a list made by this call and kept by nothing is not left behind: no unreserve follows a refusal here)
                if s.bind_reserved == 0 && b.is_empty() {
                    s.binds = None;
                }
                return Err(Status::NoMemory);
            }
            s.bind_reserved = want;
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    /// A unit [`Registry::bound_reserve`] made that no join used (the bind was refused, or the port went): given back. A no-op for an object that is gone
    /// (its slot's count starts again when a new object is placed in it).
    pub fn bound_unreserve(&self, obj: ObjId) {
        let mut gone = None;
        with_slot_in(&*self.cells, obj, |s| {
            s.bind_reserved = s.bind_reserved.saturating_sub(1);
            // (a list that nothing joined, made by a bind that was refused, is not kept: it is charged with the first binding that joins it; it is freed after
            // the slot's lock is let go)
            if s.bind_reserved == 0 && s.binds.as_ref().is_some_and(|b| b.is_empty()) {
                gone = s.binds.take();
            }
        });
        drop(gone);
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
            if out.is_some() {
                if let Some(counted) = s.binds.as_mut().and_then(|b| b.remove(&(port, slot))) {
                    s.watchers = s.watchers.saturating_sub(1);
                    if counted {
                        s.thr = s.thr.saturating_sub(1);
                    }
                    if s.watchers == 0 {
                        s.thr = 0;
                    }
                }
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
    /// What a call reaches with no `&mut Registry` (OSP4 phase 2): the cells again, the garbage events, the sweep's phase and epoch, and (ORG3) the
    /// words of the collector's protocol that calls read ([`crate::collect::Words`]).
    pub(crate) shared: alloc::sync::Arc<Shared<T>>,
    /// The job ledger a destroyed charged object's credit goes to at once (LGS3, OD342: no credit is owed): bound by the kernel when it makes its state,
    /// and by a host world's first charged creation (`Registry::bind_ledger`). A handle of the ledger, which takes no lock for a credit.
    ledger: LedgerSlot,
    /// Where a destruction's credit is made (`bind_ledger_bracket`): the kernel's runs it inside the job ledger's gate, so the frame ledger's audit
    /// never reads a credit half made (a dead job's stock drained, its chain not yet credited); `None`, as the host worlds have it: in place.
    bracket: Option<fn(&mut dyn FnMut())>,
    /// The timers' queues (OF1; OSP4: one per hart, each under its `TIMERQ`, shared with the kernel's tick) and the CPU list (OF2, ORG2: in buckets, each under
    /// its `CPUTIMERS`). A timer's own state is in its object.
    pub timers: crate::timer::TimerSet,
}

/// The kinds of peer-close watch (KSC4, `Object::close_watch`): a job's exception channel (tagged with the job), counted (`Shared::dead_peers_take`, ORG1), and a pager's
/// request channel (the kernel's end, tagged with the pager's slot), which is not counted but listed (AVR1).
pub const CLOSE_KINDS: usize = 1;
pub const CLOSE_JOB_EXC: usize = 0;
/// A pager's request channel (AVR1): not counted. The destruction of the user end pushes the pager's slot on the stack of dead pagers
/// (`Shared::pager_dead_note`), which the close's own payer carries out (`Shared::pager_dead_claim`) after its section, with no lock held.
pub const CLOSE_PAGER: usize = 1;

/// The phases of an incremental sweep (MM10, KERNEL-V1-SPEC 4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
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
/// its own lock), and the counters a hot call moves, as atomics: the garbage-making events (KSC6), the port units (OF3)
/// and the sweep's phase and epoch, with the count of grey slots, so the write barrier ([`Shared::shade`]) needs no `&mut Registry`.
///
/// **In-flight handles (SW1).** A handle moved out of a queued message into a table is taken out under the channel's lock and inserted under the reader's
/// `HT` after it; between the two it is in neither place. The take-out shades it (grey) before the channel's lock is let go, so while a sweep runs the
/// marker cannot miss it: a grey object is never freed, and a pass does not leave marking while a grey slot remains. A take-out made before the pass
/// began needs no shade: the pass's roots are shaded from the tables after it began, and the kernel runs the take-out and the insert in one
/// section with respect to the start of a pass (today: on the full path; with no `OBJ0`, inside an epoch pin that the pass's start waits out).
pub struct Shared<T: Object> {
    cells: alloc::sync::Arc<dyn SlotCells<T>>,
    /// KSC6: the events that can make garbage, since boot: a reference dropped while its object lives on (a holder going), and a handle moved into a message
    /// (`note_transfer`). Garbage is made only by one of them (the last outside reference to a cycle going or going into a queue), so a pass that began after
    /// the n-th has seen all the garbage the first n made.
    events: AtomicU64,
    /// Entries the port notes and the polls looked at, since the registry was made (OF3: the cost of keeping the ready lists, as units the host tests hold to a
    /// bound: a touch costs one unit per binding of the touched object, a poll one per packet taken).
    port_units: AtomicU64,
    /// The messages the collector's pass and the sweep have looked at, since the registry was made (IPK4: a queue is followed in slices, through the messages that carry
    /// handles, `Object::held_slice`: a unit the host tests hold to a bound). One add a slice.
    held_visits: AtomicU64,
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
    /// The objects admitted: the live ones and the promised ones not made yet, in one word, so that the admission against the cap is one compare-and-swap of
    /// it alone (ORG2: a promise and a creation racing cannot both pass on a stale look at the other's count). Moved up by every admission
    /// ([`Shared::admit_live`], a promise) and down by a destruction ([`Shared::release_slot`]) or a refusal after an admission ([`Shared::unadmit`]); a
    /// promised object made later moves only `promised`. The live objects are this less `promised` ([`Shared::live`]).
    live: AtomicUsize,
    /// Objects whose room was promised (`Registry::promise`, T257: a thread's exception, OD155 (4)) and that are not made yet: every `reserve_for`
    /// keeps room for them too, and they count against `cap`, so a promised object is made later with nothing allocated (`create_promised`).
    /// Changed only by the full path.
    promised: AtomicUsize,
    /// The most objects that may be live (the backstop, PL8: the default is `abi::limits::MAX_OBJECTS`; the kernel sets it from RAM at boot).
    cap: AtomicUsize,
    /// The koid the next object gets (a counter from 1, CNT1; test builds start it high, `Registry::fast_forward_koid`).
    next_koid: AtomicU64,
    /// A negative control's shared vector of one (`fault-stash-shared`: the full path's old `stash`, a vector of vacant slots every creating call took from
    /// and put to with no lock): the slot the last `reserve_for` took, which the next creation, whoever's, places its object in.
    #[cfg(feature = "fault-stash-shared")]
    fault_stash: AtomicU64,
    /// ORG1 (KSC4): the watched objects whose peer was destroyed, per kind of watch, since the owner's reaper last took the count: a destruction that tells a
    /// watched survivor adds one (after the survivor's word is stored); the reaper swaps it to 0 and, if it was not, looks at the objects it keeps
    /// (`Object::close_watch`; a death that comes during the look adds one again, so the next look finds it).
    dead_peers: [crate::sync::AtomicU64; CLOSE_KINDS],
    /// AVR1: the top of the stack of pagers whose request channel lost its reader (a pager's slot plus one; 0: none), linked through `Aux::plink`.
    pager_dead: crate::sync::AtomicU32,
    /// ORG1 (K6): adds to an object's bindings that found no room made (a defect: `bound_reserve` comes first). A statistic.
    short_binds: core::sync::atomic::AtomicU32,
    /// HR2 (INVARIANTS J15): the dying lists handed to the collector by threads that may not pay them (`Dying::orphan`): the top of the slots that hold
    /// references and of those that wait for a cleanup, and the watched peers' bits. Pushed with a whole list by compare-and-swap, taken whole by a swap.
    orphans: [crate::sync::AtomicU32; 3],
    /// ORG1 (K9): the slices of owed references paid since boot (`Dying::pay` over a non-empty list), a statistic (`debug_stat` 333).
    slices_paid: AtomicU64,
    /// ORG1 (the leak oracle, `debug_stat` 326): the references the destructions begun put on dying lists (`pushed`) and those paid, and the shells begun and
    /// ended. A shell is a destroyed body that stays in its slot until its references are paid (and its cleanup is handed out): it is out of `live` and
    /// the ledger, so only these counters see one that was never paid. Relaxed words, one add per destruction (as `live`'s), read as a difference.
    dy: [AtomicU64; 4],
    /// The collector's protocol words (ORG3, K2, K21, K26): the threshold and the asked-for flag a call reads, the pass numbers the room wait reads, the lift's
    /// asks. Written by the collector under its own lock (the threshold, the numbers) and by calls with one atomic step (an ask); read by calls with no lock.
    pub(crate) pass: crate::collect::Words,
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
    pub(crate) restart_due: core::sync::atomic::AtomicBool,
}

/// A vacant slot for one object, and the koid it will have (ORG2, K1): taken from the hart's cache of free slots with the admission against the cap
/// ([`Shared::admit_live`]), so the object made in it needs nothing from any shared place. The ticket is the call's alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotTicket {
    index: u32,
    /// The koid, from 1 (never 0: an `Option<SlotTicket>` is as small as a ticket).
    koid: core::num::NonZeroU64,
}

impl SlotTicket {
    /// The slot's index (audits and the models).
    pub fn index(&self) -> u32 {
        self.index
    }

    /// The koid the object will get.
    pub fn koid(&self) -> u64 {
        self.koid.get()
    }
}

/// The slots one creating call holds (at most two: a channel or a socket makes a pair), in its [`crate::ipc::Quota`]: taken by
/// [`Registry::reserve_for`], used by `create_charged`, and what is left when the call is refused is given back ([`Registry::give_back`]). Kept small
/// (a frame of the kernel's holds one: KT13): the slots' indices, the first koid (the second ticket's is the next) and how many are held.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SlotTickets {
    idx: [u32; 2],
    first_koid: u64,
    held: u8,
}

impl SlotTickets {
    pub const fn new() -> SlotTickets {
        SlotTickets {
            idx: [0; 2],
            first_koid: 0,
            held: 0,
        }
    }

    /// How many tickets are held.
    pub fn len(&self) -> usize {
        usize::from(self.held)
    }

    pub fn is_empty(&self) -> bool {
        self.held == 0
    }

    /// Hold `n` tickets of slots `idx` with consecutive koids from `first` (a call takes them once: it holds none yet).
    fn fill(&mut self, idx: [u32; 2], n: u8, first: u64) {
        debug_assert!(self.held == 0 && n <= 2, "a call takes its tickets once");
        self.idx = idx;
        self.first_koid = first;
        self.held = n;
    }

    /// The ticket `i` of those held (audits).
    fn at(&self, i: u8) -> Option<SlotTicket> {
        let index = *self.idx.get(usize::from(i))?;
        let koid = core::num::NonZeroU64::new(self.first_koid.saturating_add(u64::from(i)))?;
        (i < self.held).then_some(SlotTicket { index, koid })
    }

    /// The first ticket held, if any (audits).
    pub fn first(&self) -> Option<SlotTicket> {
        self.at(0)
    }

    /// One ticket (the last).
    pub fn pop(&mut self) -> Option<SlotTicket> {
        let i = self.held.checked_sub(1)?;
        let x = self.at(i);
        self.held = i;
        x
    }
}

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
            events: AtomicU64::new(0),
            port_units: AtomicU64::new(0),
            held_visits: AtomicU64::new(0),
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
            #[cfg(feature = "fault-stash-shared")]
            fault_stash: AtomicU64::new(u64::MAX),
            dead_peers: [crate::sync::AtomicU64::new(0)],
            pager_dead: crate::sync::AtomicU32::new(0),
            short_binds: core::sync::atomic::AtomicU32::new(0),
            orphans: [
                crate::sync::AtomicU32::new(NIL),
                crate::sync::AtomicU32::new(NIL),
                crate::sync::AtomicU32::new(0),
            ],
            slices_paid: AtomicU64::new(0),
            dy: [const { AtomicU64::new(0) }; 4],
            pass: crate::collect::Words::new(SWEEP_MIN),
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

    /// The handed-over lists' heads, copied (a frame of its own, as `copy_dy`).
    #[inline(never)]
    fn copy_orphans(&self) -> [crate::sync::AtomicU32; 3] {
        let [a, b, c] = &self.orphans;
        [a, b, c].map(|x| crate::sync::AtomicU32::new(x.load(SeqCst)))
    }

    /// Put the list of slots that begins at `first` (linked by `dlink`, the caller's alone) on the handed-over list `ready` names.
    pub(crate) fn orphan_push(&self, ready: bool, first: u32) {
        if first == NIL {
            return;
        }
        let [refs, cleanups, _] = &self.orphans;
        let top = if ready { cleanups } else { refs };
        let mut last = first;
        while self.link(last, Link::Dying) != NIL {
            last = self.link(last, Link::Dying);
        }
        let mut old = top.load(SeqCst);
        loop {
            self.set_link(last, Link::Dying, old);
            match top.compare_exchange(old, first, SeqCst, SeqCst) {
                Ok(_) => return,
                Err(now) => old = now,
            }
        }
    }

    /// Take a handed-over list whole: its first slot (`NIL` for none), the caller's alone from here.
    pub(crate) fn orphan_take(&self, ready: bool) -> u32 {
        let [refs, cleanups, _] = &self.orphans;
        if ready { cleanups } else { refs }.swap(NIL, SeqCst)
    }

    /// The watched peers' bits of the lists handed over (`Dying::orphan`), and their take.
    pub(crate) fn orphan_note_dead(&self, bits: u8) {
        let [_, _, dead] = &self.orphans;
        dead.fetch_or(u32::from(bits), SeqCst);
    }

    /// The bits `orphan_note_dead` collected, taken.
    pub(crate) fn orphan_take_dead(&self) -> u8 {
        let [_, _, dead] = &self.orphans;
        u8::try_from(dead.swap(0, SeqCst)).unwrap_or(0)
    }

    /// Is a dying list handed over and not taken?
    pub fn orphans_pending(&self) -> bool {
        let [refs, cleanups, dead] = &self.orphans;
        refs.load(SeqCst) != NIL || cleanups.load(SeqCst) != NIL || dead.load(SeqCst) != 0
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
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the observer table grows while the registry is its only owner)
    fn with_recs(&self, cap: usize) -> Shared<T> {
        Shared {
            cells: self.cells.clone(),
            events: AtomicU64::new(self.events()),
            port_units: AtomicU64::new(self.port_units()),
            held_visits: AtomicU64::new(self.held_visits()),
            phase: AtomicU8::new(self.phase.load(SeqCst)),
            epoch: AtomicU64::new(self.epoch()),
            greys: AtomicUsize::new(self.greys()),
            recs: self.recs.grown(cap),
            obs: self.obs.copy(),
            bound: AtomicBool::new(self.bound.load(SeqCst)),
            live: AtomicUsize::new(self.live.load(SeqCst)),
            promised: AtomicUsize::new(self.promised.load(SeqCst)),
            cap: AtomicUsize::new(self.cap.load(SeqCst)),
            next_koid: AtomicU64::new(self.next_koid.load(SeqCst)),
            #[cfg(feature = "fault-stash-shared")]
            fault_stash: AtomicU64::new(self.fault_stash.load(SeqCst)),
            dead_peers: self.copy_dead_peers(),
            pager_dead: crate::sync::AtomicU32::new(self.pager_dead.load(SeqCst)),
            short_binds: core::sync::atomic::AtomicU32::new(self.short_binds.load(Relaxed)),
            orphans: self.copy_orphans(),
            slices_paid: AtomicU64::new(self.slices_paid.load(Relaxed)),
            dy: self.copy_dy(),
            pass: self.pass.copy(),
            first_gen: AtomicU64::new(self.first_gen.load(SeqCst)),
            inflight: crate::sync::AtomicUsize::new(self.inflight.load(SeqCst)),
            ihead: crate::sync::AtomicU32::new(self.ihead.load(SeqCst)),
            ghead: crate::sync::AtomicU32::new(self.ghead.load(SeqCst)),
            pending: crate::sync::AtomicUsize::new(self.pending.load(SeqCst)),
            #[cfg(feature = "fault-collect-restart")]
            restart_due: core::sync::atomic::AtomicBool::new(self.restart_due.load(SeqCst)),
        }
    }

    /// The objects admitted: the live ones and the promised ones not made yet (what the cap limits).
    pub fn admitted(&self) -> usize {
        self.live.load(SeqCst)
    }

    /// The live objects (the admitted ones less the promised ones not made yet: two reads, so a count taken beside a promise may be one off).
    pub fn live(&self) -> usize {
        self.live
            .load(SeqCst)
            .saturating_sub(self.promised.load(SeqCst))
    }

    /// A promise given back or used (the full path's, on the full path).
    fn unpromise(&self) {
        let _ = update_usize(&self.promised, |p| Some(p.saturating_sub(1)));
    }

    /// Make `obj` with one reference (the caller's), charged to `job` by the caller, with only `&Shared`, from any hart, beside other creations and
    /// the full path (OSP5). `Err` and nothing changed when the cap is reached with the promised objects counted, or the koids are at their end (both
    /// NO_MEMORY), or no slot (the store could not grow: NO_MEMORY). The same three steps the full path's `reserve_for` takes (ORG2): the admission is one
    /// compare-and-swap of `live`, so two creations cannot both pass on one look, and `live` never passes `cap - promised`.
    pub fn create(&self, obj: T, job: Option<JobId>) -> Result<ObjId, abi::status::Status> {
        let mut t = SlotTickets::new();
        self.tickets_take(&mut t, 1)?;
        Ok(self.place_ticket(&mut t, obj, job))
    }

    /// `n` tickets for the call that holds `t` (ORG2, K1, P15): the admission of `n` objects against the cap (one compare-and-swap of `live`, the promised
    /// ones counted), then `n` vacant slots from this hart's cache (a refill or a growth of the table is `SLOTLIST` or `SLOTGROW`), then `n` koids. Nothing
    /// is held on `Err` (NO_MEMORY). No lock of the registry's, and no vector the calls share: each call's slots are its own until it places an object in
    /// them or gives them back.
    pub fn tickets_take(&self, t: &mut SlotTickets, n: usize) -> Result<(), abi::status::Status> {
        if !self.admit_live(n) {
            return Err(abi::status::Status::NoMemory);
        }
        let mut idx = [0u32; 2];
        let mut got = 0usize;
        while got < n {
            let Some(index) = self.cells.take_free() else {
                // (the admission of the slots not had goes back with the ones had)
                self.unadmit(n.saturating_sub(got));
                for &i in idx.iter().take(got) {
                    self.cells.give_free(i);
                    self.unadmit(1);
                }
                return Err(abi::status::Status::NoMemory);
            };
            if let Some(e) = idx.get_mut(got) {
                *e = index;
            }
            got = got.saturating_add(1);
        }
        let Some(first) = self.take_koids(n) else {
            for &i in idx.iter().take(got) {
                self.cells.give_free(i);
                self.unadmit(1);
            }
            return Err(abi::status::Status::NoMemory);
        };
        #[cfg(feature = "fault-stash-shared")]
        self.fault_stash.store(u64::from(idx[0]), SeqCst);
        t.fill(idx, got as u8, first);
        Ok(())
    }

    /// The tickets in `t` given back (a refused call, or an exception's promise unused): each slot to this hart's cache (it was never published, so no
    /// reader can hold it: no epoch), and the admission of each. Its koid is not used again (a gap in the counter).
    pub fn ticket_return(&self, t: &mut SlotTickets) {
        while let Some(x) = t.pop() {
            self.cells.give_free(x.index);
            self.unadmit(1);
        }
    }

    /// Place `obj` in a slot of the call's tickets: its koid and its admission were taken with it (ORG2). The ticket is used up.
    #[allow(clippy::panic)] // INVARIANT: a creating call passes `reserve_for` first; a ticket missing here is a kernel bug that no refusal can answer
    pub(crate) fn place_ticket(&self, t: &mut SlotTickets, obj: T, job: Option<JobId>) -> ObjId {
        let Some(x) = t.pop() else {
            panic!("an object made with no slot ticket");
        };
        self.place_ticketed(x, obj, job)
    }

    /// `place_ticket` for the ticket itself (a promised object's).
    pub(crate) fn place_ticketed(&self, x: SlotTicket, obj: T, job: Option<JobId>) -> ObjId {
        #[cfg(feature = "fault-stash-shared")]
        let x = {
            // (the old stash: the slot is the one the last taker of the shared vector left, which another creator took too)
            let i = self.fault_stash.load(SeqCst);
            SlotTicket {
                index: u32::try_from(i).unwrap_or(x.index),
                koid: x.koid,
            }
        };
        self.place(x.index, obj, job, x.koid.get())
    }

    /// The admission of `n` objects (ORG2, [`Shared::tickets_take`], [`Registry::promise`]): the admitted count moved up by `n` in one compare-and-swap if it
    /// stays at or below the cap, the promised objects in it already. False, and nothing changed, otherwise. The cap is read again at every attempt (inside
    /// the closure), so a cap lowered meanwhile is seen. Exact: no other word is read, so no creation and promise racing it can both pass.
    pub(crate) fn admit_live(&self, n: usize) -> bool {
        let Ok(old) = update_usize(&self.live, |l| {
            l.checked_add(n).filter(|&t| t <= self.cap.load(SeqCst))
        }) else {
            return false;
        };
        // (the cap is read again after the admission stands: `set_cap_checked` swaps the cap and then reads the admitted count, so one of the two sees the other. A cap
        // lowered between the closure's read and the swap that admitted is seen here, and the admission goes back: P26's `live` over `cap` is never left standing)
        if old.saturating_add(n) > self.cap.load(SeqCst) {
            self.unadmit(n);
            return false;
        }
        true
    }

    /// Would [`Shared::admit_live`] admit `n` now? A read: nothing is taken, so a concurrent creation is never refused for it.
    pub(crate) fn would_admit(&self, n: usize) -> bool {
        self.live
            .load(SeqCst)
            .checked_add(n)
            .is_some_and(|t| t <= self.cap.load(SeqCst))
    }

    /// An admission ([`Shared::admit_live`]) given back: no object was made.
    pub(crate) fn unadmit(&self, n: usize) {
        let _ = update_usize(&self.live, |l| Some(l.saturating_sub(n)));
    }

    /// `n` koids, the first of them (OSP5, CNT1): `None`, and nothing taken, when they would pass the counter's end (the last value, `u64::MAX`, is never
    /// issued: the counter refuses at its end, it does not wrap or repeat).
    pub(crate) fn take_koids(&self, n: usize) -> Option<u64> {
        update_u64(&self.next_koid, |k| k.checked_add(n as u64)).ok()
    }

    /// An admitted hot creation placed (the caller passed [`Shared::admit_live`], took its slot and its koid): `obj` in the vacant slot `index`, live.
    pub(crate) fn place_new(&self, index: u32, obj: T, job: Option<JobId>, koid: u64) -> ObjId {
        debug_assert!(
            obj.track_key().is_none(),
            "an object with a track key is made with a ticket"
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
        let th = self.pass.threshold();
        (self.phase() == Phase::Idle && !self.pass.wanted() && count > th)
            || count > th.saturating_add(th / 2)
    }

    /// The objects with a reference in a queued message (OSP6).
    pub fn inflight(&self) -> usize {
        self.inflight.load(SeqCst)
    }

    /// `id`'s peer as its hint names it (IPF1, [`Aux`]): the object in that slot now, read with no lock. `None`: no hint, or the slot is empty.
    pub fn peer_hint(&self, id: ObjId) -> Option<ObjId> {
        let i = aux_do(&*self.cells, id.index, |a| {
            a.peer.load(crate::sync::Ordering::Relaxed)
        })?;
        if i == NIL {
            return None;
        }
        self.cells.published(i).map(|gen| ObjId::from_parts(i, gen))
    }

    /// The two ends of a new channel: each one's hint names the other (IPF1; made before either handle is published).
    pub fn set_peer_hints(&self, a: ObjId, b: ObjId) {
        for (x, y) in [(a, b), (b, a)] {
            aux_do(&*self.cells, x.index, |aux| {
                aux.peer.store(y.index, crate::sync::Ordering::Relaxed)
            });
        }
    }

    /// Channel end `id`'s messages out with a read ([`Aux`]). Under the end's lock the value is never below the true one: it rises only there.
    pub fn lent(&self, id: ObjId) -> u32 {
        aux_do(&*self.cells, id.index, |a| {
            let w = a.lent.load(crate::sync::Ordering::Acquire);
            if w >> LENT_BITS == id.gen & LENT_GEN {
                (w & LENT_COUNT) as u32
            } else {
                0
            }
        })
        .unwrap_or(0)
    }

    /// Whether a message with handles was ever put into `id`'s queue ([`Aux`]): a one-section read of an end that never had one takes no `HT`. A hint:
    /// a read that guessed wrong holds the message and reads it the held way.
    pub fn carries(&self, id: ObjId) -> bool {
        aux_do(&*self.cells, id.index, |a| {
            let w = a.lent.load(crate::sync::Ordering::Acquire);
            w >> LENT_BITS == id.gen & LENT_GEN && w & LENT_CARRIES != 0
        })
        .unwrap_or(false)
    }

    /// A message with handles goes into `id`'s queue (the end's lock held).
    pub fn set_carries(&self, id: ObjId) {
        self.lent_update(id, |w| w | LENT_CARRIES);
    }

    /// `f` of `id`'s `lent` word, one of another generation's (or a fresh one) starting at nothing. The end's lock held.
    fn lent_update(&self, id: ObjId, f: impl Fn(u64) -> u64) {
        aux_do(&*self.cells, id.index, |a| {
            // (the only writer of a generation holds the end's lock; a lowerer with no lock changes the count between the load and the exchange)
            let mut w = a.lent.load(crate::sync::Ordering::Acquire);
            loop {
                let mine = if w >> LENT_BITS == id.gen & LENT_GEN {
                    w
                } else {
                    (id.gen & LENT_GEN) << LENT_BITS
                };
                match a.lent.compare_exchange(
                    w,
                    f(mine),
                    crate::sync::Ordering::AcqRel,
                    crate::sync::Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(now) => w = now,
                }
            }
        });
    }

    /// One more message of `id`'s queue is out with a read (the end's lock held).
    pub fn lend(&self, id: ObjId) {
        self.lent_update(id, |w| w.wrapping_add(1));
    }

    /// Whether a message of `id`'s queue is out with a read, noting that a read of the end is about to be told SHOULD_WAIT for it: the last read that
    /// ends then tells the end's waiters again ([`Shared::unlend`]). One step with that read's lowering of the count. The end's lock held.
    pub fn lent_wanted(&self, id: ObjId) -> bool {
        aux_do(&*self.cells, id.index, |a| {
            let mut w = a.lent.load(crate::sync::Ordering::Acquire);
            while w >> LENT_BITS == id.gen & LENT_GEN && w & LENT_COUNT != 0 {
                match a.lent.compare_exchange(
                    w,
                    w | LENT_WANTED,
                    crate::sync::Ordering::AcqRel,
                    crate::sync::Ordering::Acquire,
                ) {
                    Ok(_) => return true,
                    Err(now) => w = now,
                }
            }
            false
        })
        .unwrap_or(false)
    }

    /// A read with one of `id`'s messages ended: nothing for an end that is gone and whose slot another object lent from since. True when it was the
    /// last one and a read was turned away meanwhile ([`Shared::lent_wanted`]): the caller settles the end.
    pub fn unlend(&self, id: ObjId) -> bool {
        aux_do(&*self.cells, id.index, |a| {
            let mut w = a.lent.load(crate::sync::Ordering::Acquire);
            while w >> LENT_BITS == id.gen & LENT_GEN && w & LENT_COUNT != 0 {
                let last = w & LENT_COUNT == 1;
                let next = w.wrapping_sub(1) & if last { !LENT_WANTED } else { u64::MAX };
                match a.lent.compare_exchange(
                    w,
                    next,
                    crate::sync::Ordering::AcqRel,
                    crate::sync::Ordering::Acquire,
                ) {
                    Ok(_) => return last && w & LENT_WANTED != 0,
                    Err(now) => w = now,
                }
            }
            false
        })
        .unwrap_or(false)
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

    /// KSC6 with no `&mut Registry`: a reference went and its object lives on (a hot close of one handle of several).
    pub fn note_drop(&self) {
        self.note_event();
        #[cfg(feature = "fault-collect-restart")]
        self.restart_due.store(true, SeqCst);
    }

    /// The concurrency limit of port `id` (0: none), read with no lock; `None` when `id` is not live. For a port's id only.
    pub fn port_limit(&self, id: ObjId) -> Option<u32> {
        if self.cells.published(id.index) != Some(id.gen) {
            return None;
        }
        let mut limit = 0;
        self.cells
            .aux(id.index, &mut |a| limit = a.port.limit_of(id.gen));
        Some(limit)
    }

    /// The threads counted against port `id` (IPF2); `None` when it is not live.
    pub fn port_running(&self, id: ObjId) -> Option<u32> {
        if self.cells.published(id.index) != Some(id.gen) {
            return None;
        }
        let mut running = 0;
        self.cells
            .aux(id.index, &mut |a| running = a.port.running());
        Some(running)
    }

    /// A port with limit `limit` was made as `id` (before any handle names it).
    pub(crate) fn port_gate_reset(&self, id: ObjId, limit: u32) {
        self.cells
            .aux(id.index, &mut |a| a.port.reset(id.gen, limit));
    }

    /// The gates of the ports in these slots, for the scheduler's hook ([`crate::portwait::PortHooks`]).
    pub fn port_gates(&self) -> alloc::sync::Arc<dyn crate::portwait::PortGates> {
        alloc::sync::Arc::new(CellGates(self.cells.clone()))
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
        let born_mark = if self.phase() == Phase::Idle || cfg!(feature = "fault-born-white") {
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
            slot.fill = 0;
            slot.thr = 0;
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
            let shown = crate::observe::derived_shown_in(&*self.cells, id).unwrap_or_default();
            with_slot_in(&*self.cells, id, |s| {
                s.sig = shown.word;
                s.fill = shown.fill;
            });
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

    /// AVR1: pager slot `index` goes on the stack of pagers whose request channel lost its reader (the survivor was told in the destruction that took the user
    /// end; no lock, no allocation). A pager already on it stays where it is (a 0 to 1 compare-and-swap of its link: the reaper's release store of 0 is what it
    /// reads). The reaper looks at the pager **after** it took the slot off (`pager_dead_next`), so a death that finds the slot listed is seen by that look.
    pub(crate) fn pager_dead_note(&self, index: u32) -> bool {
        let Some(()) = aux_do(&*self.cells, index, |a| {
            if a.plink
                .compare_exchange(
                    0,
                    1,
                    crate::sync::Ordering::AcqRel,
                    crate::sync::Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
            let me = index.saturating_add(1);
            let mut top = self.pager_dead.load(crate::sync::Ordering::Relaxed);
            loop {
                a.plink
                    .store(top.saturating_add(1), crate::sync::Ordering::Relaxed);
                match self.pager_dead.compare_exchange_weak(
                    top,
                    me,
                    crate::sync::Ordering::Release,
                    crate::sync::Ordering::Relaxed,
                ) {
                    Ok(_) => return,
                    Err(now) => top = now,
                }
            }
        }) else {
            return false;
        };
        true
    }

    /// AVR1: is a pager's death waiting to be carried out? One load (every call's end looks).
    pub fn pager_dead_pending(&self) -> bool {
        self.pager_dead.load(crate::sync::Ordering::Acquire) != 0
    }

    /// AVR1: take every pager off the stack of dead pagers at once (one swap: the list is the caller's alone). The cursor [`Shared::pager_dead_next`] walks; 0
    /// for an empty stack.
    pub fn pager_dead_claim(&self) -> u32 {
        // (negative control `fault-pager-dead-store`: the stack read and then cleared by a store, so a pager listed between the two is lost)
        #[cfg(feature = "fault-pager-dead-store")]
        {
            let top = self.pager_dead.load(crate::sync::Ordering::Acquire);
            self.pager_dead.store(0, crate::sync::Ordering::Release);
            top
        }
        #[cfg(not(feature = "fault-pager-dead-store"))]
        self.pager_dead.swap(0, crate::sync::Ordering::Acquire)
    }

    /// AVR1: the next pager of a claimed list, the cursor moved on (0 at the end): the object now in that slot (`ObjId::NONE` for an empty slot), whose link is
    /// cleared **after** the next one was read, so a death after this call lists the pager again and the caller's look at it, which comes after, sees what a
    /// refused note would have said.
    pub fn pager_dead_next(&self, cursor: &mut u32) -> Option<ObjId> {
        let me = cursor.checked_sub(1)?;
        let link = aux_do(&*self.cells, me, |a| {
            let l = a.plink.load(crate::sync::Ordering::Acquire);
            a.plink.store(0, crate::sync::Ordering::Release);
            l
        });
        let Some(link) = link else {
            *cursor = 0;
            return Some(ObjId::NONE);
        };
        *cursor = link.saturating_sub(1);
        Some(
            self.cells
                .published(me)
                .map_or(ObjId::NONE, |g| ObjId::from_parts(me, g)),
        )
    }

    /// AVR1: the object now living in slot `index` (read with no lock), if any.
    pub fn live_at(&self, index: u32) -> Option<ObjId> {
        self.cells
            .published(index)
            .map(|g| ObjId::from_parts(index, g))
    }

    /// AVR1: mark the user end `user` of a pager's request channel: a read that takes a message from it flushes the pager in slot `pager`. **`SeqCst`**, and
    /// the caller tries its write once more after (a reader that took its message before the mark is stored is seen by that write, one after it sees the mark).
    /// Nothing for an end that is gone.
    pub fn flush_mark_set(&self, user: ObjId, pager: u32) {
        if self.cells.published(user.index) != Some(user.gen) {
            return;
        }
        aux_do(&*self.cells, user.index, |a| {
            let w = (user.gen & 0xFFFF_FFFF) << 32 | u64::from(pager.saturating_add(1));
            a.flush.store(w, crate::sync::Ordering::SeqCst);
        });
    }

    /// AVR1: `take` (the removal of a message from end `id`'s queue) and then the end's mark, taken (0: none): **the order is the protocol's** (a flusher stores the
    /// mark and then tries its write once more; the reader's message leaves and then the mark is looked at, so one of the two sees the other). Every read path that takes a message
    /// from a pager's request channel goes through here, and the model checks (`pager_events_loom`) run this same function. Negative control
    /// `fault-pager-mark-load-first`: the mark is looked at before the message leaves.
    pub fn marked_after<R>(&self, id: ObjId, take: impl FnOnce() -> R) -> (R, u32) {
        #[cfg(feature = "fault-pager-mark-load-first")]
        {
            let mark = self.flush_mark_take(id);
            let r = take();
            (r, mark)
        }
        #[cfg(not(feature = "fault-pager-mark-load-first"))]
        {
            let r = take();
            let mark = self.flush_mark_take(id);
            (r, mark)
        }
    }

    /// AVR1: the mark on end `id`, taken (0: none). One `SeqCst` load when there is none (the read path's cost); the read calls it **after** its message left
    /// the queue. The pager's slot plus one.
    pub fn flush_mark_take(&self, id: ObjId) -> u32 {
        aux_do(&*self.cells, id.index, |a| {
            if a.flush.load(crate::sync::Ordering::SeqCst) == 0 {
                return 0;
            }
            let w = a.flush.swap(0, crate::sync::Ordering::SeqCst);
            if w >> 32 == id.gen & 0xFFFF_FFFF {
                (w & 0xFFFF_FFFF) as u32
            } else {
                0
            }
        })
        .unwrap_or(0)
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
    /// reference that no list holds any more (a leak) leaves them above 0 for good, which no other count shows (the shell is out of `live`).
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

    /// The observer records.
    pub fn recs(&self) -> &crate::obsrec::RecArena {
        &self.recs
    }

    /// The slots.
    pub fn cells(&self) -> &dyn SlotCells<T> {
        &*self.cells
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

    /// The messages looked at by the collector and the sweep so far (IPK4).
    pub fn held_visits(&self) -> u64 {
        self.held_visits.load(Relaxed)
    }

    /// Count `n` messages looked at by a slice (IPK4).
    pub fn held_visits_add(&self, n: u64) {
        self.held_visits.fetch_add(n, Relaxed);
    }

    /// The port units' counter (the observers' cascade adds to it with no `T`).
    pub(crate) fn port_units_cell(&self) -> &AtomicU64 {
        &self.port_units
    }

    pub(crate) fn phase(&self) -> Phase {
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

    pub(crate) fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, SeqCst);
    }

    /// The number of the current (or last) sweep.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(SeqCst)
    }

    /// A new sweep's number (a u64 counter: it does not wrap in any lifetime).
    pub(crate) fn epoch_next(&self) {
        self.epoch.fetch_add(1, SeqCst);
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
        // (the negative control: the barrier marks nothing while a sweep marks, so a handle that moves after its holder was followed is never seen)
        if cfg!(feature = "fault-shade-no-grey") {
            return;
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

    pub(crate) fn set_mark(&self, i: u32, m: u64) -> u64 {
        let old = self.cells.swap_mark(i, m);
        if old & GREY != 0 {
            self.greys.fetch_sub(1, SeqCst);
        }
        old
    }

    /// Is slot `i` reached by the running (or last) sweep (black or grey)? (Not inlined: `free_some`'s frame stays small, KT13.)
    #[inline(never)]
    pub(crate) fn reached(&self, i: u32, epoch: u64) -> bool {
        self.cells.mark(i) & !GREY == epoch
    }

    /// Make slot `i` black if it is grey: true when it was (its references are the caller's to follow).
    /// (A grey mark of an earlier pass, which a pass that ended leaves nowhere, would be made white for this one.)
    pub(crate) fn blacken(&self, i: u32, epoch: u64) -> bool {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// The wait of a call that has not waited ([`RoomWait::new`]). Not derived: a zeroed `covered_by` says "covered by events 0", so the first refusal would be
/// judged as one whose pass had ended, and answered at once whenever the last pass freed nothing.
impl Default for RoomWait {
    fn default() -> Self {
        RoomWait::new()
    }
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
/// The messages of a queue one unit of the collector's pass or of the sweep looks at (`Object::held_slice`, IPK4).
pub const HELD_SLICE_MSGS: usize = 256;
/// The references one slice gives, about: a slice ends at the message that takes it past this (a message holds at most `MAX_MSG_HANDLES`), so the sweep's buffer of them
/// is `HELD_SLICE_REFS + MAX_MSG_HANDLES`.
pub const HELD_SLICE_REFS: usize = 4096;

impl<T: Object> Registry<T> {
    /// A registry over the host tests' store of cells (`StdCells`, feature `std-cells`).
    #[cfg(feature = "std-cells")]
    pub fn new() -> Registry<T> {
        Registry::with_cells(alloc::sync::Arc::new(crate::stdcells::StdCells::new()))
    }

    /// A registry whose slots live in `cells` (an empty store: the kernel's `klock::objcells::SpinCells`, OSP4).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the registry is made once, by `UserState::new`)
    pub fn with_cells(cells: alloc::sync::Arc<dyn SlotCells<T>>) -> Registry<T> {
        Registry {
            shared: alloc::sync::Arc::new(Shared::new(cells.clone())),
            cells,
            ledger: LedgerSlot::new(),
            bracket: None,
            timers: crate::timer::TimerSet::new(),
        }
    }

    /// [`Shared::bound_reserve`].
    pub fn bound_reserve(&self, obj: ObjId) -> Result<(), abi::status::Status> {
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

    /// The messages the collector and the sweep have looked at (`Shared::held_visits`).
    pub fn held_visits(&self) -> u64 {
        self.shared.held_visits()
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

    /// Room for `n` more objects (the early look every creating call makes first, PL8 and CNT1): NO_MEMORY when the live and promised objects and these
    /// would pass the cap (the admission [`Shared::admit_live`] makes, with the same limit), or when the koids left would not cover `n`. Changes nothing:
    /// the admission that holds is `reserve_for`'s, a compare-and-swap, so a call that passes this and then finds the room gone is refused there.
    pub fn admit(&self, n: usize) -> Result<(), abi::status::Status> {
        if !self.shared.would_admit(n) {
            return Err(abi::status::Status::NoMemory);
        }
        if (n as u64) > u64::MAX.saturating_sub(self.next_koid()) {
            return Err(abi::status::Status::NoMemory);
        }
        Ok(())
    }

    /// The koid the next object gets (audits and the end-of-range boot).
    pub fn next_koid(&self) -> u64 {
        self.shared.next_koid.load(SeqCst)
    }

    /// For test builds (`ff=koid:<n>`): the next object gets koid `n` (at boot, before any lock-free creation).
    pub fn fast_forward_koid(&self, n: u64) {
        self.shared.next_koid.store(n.max(1), SeqCst);
    }

    /// For test builds (`ff=objgen:<n>`): slots never used before start at generation `n`, so the retirement of an exhausted slot is reached in a few
    /// reuses.
    pub fn set_first_generation(&self, n: u64) {
        self.shared.first_gen.store(n.min(GEN_LAST), SeqCst);
    }

    /// Store an object with one reference (the caller's, to be moved into a handle). It is not charged to any job. The convenience of the pure tests and
    /// of the kernel's own objects made at boot: it takes its own ticket ([`Registry::reserve_for`]), which the cap may refuse (a panic: nothing runs
    /// there to answer it).
    pub fn create(&self, obj: T) -> ObjId {
        self.create_charged_alone(obj, None)
    }

    /// Like `create`, for an object the caller has charged to `job` (one object): destroying it
    /// credits it at once (to the ledger bound, `bind_ledger`).
    pub fn create_in(&self, obj: T, job: JobId) -> ObjId {
        self.create_charged_alone(obj, Some(job))
    }

    /// `create_charged` with a ticket of its own.
    #[allow(clippy::expect_used)] // INVARIANT: a test or boot caller; out of room there nothing runs
    fn create_charged_alone(&self, obj: T, job: Option<JobId>) -> ObjId {
        let mut t = SlotTickets::new();
        self.reserve_for(&mut t, 1).expect("room for an object");
        self.create_charged(&mut t, obj, job)
    }

    /// Make `obj` in a slot of the call's tickets `t` (`reserve_for` took them), charged to `job` by the caller: one reference, the caller's. Takes no
    /// lock of the registry's and nothing from any shared place (ORG2, K1): the slot, its koid and its admission are the ticket's.
    pub fn create_charged(&self, t: &mut SlotTickets, obj: T, job: Option<JobId>) -> ObjId {
        self.shared.place_ticket(t, obj, job)
    }

    /// `create_charged` for an object that holds its own koid (a process object's id is its koid, KERNEL-V1-SPEC 3.3): `make` builds the object from the
    /// ticket's koid. `make` must not panic: the slot and the admission are taken by then.
    #[allow(clippy::panic)] // INVARIANT: as `create_charged`'s
    pub fn create_charged_with(
        &self,
        t: &mut SlotTickets,
        make: impl FnOnce(u64) -> T,
        job: Option<JobId>,
    ) -> ObjId {
        let Some(x) = t.pop() else {
            panic!("an object made with no slot ticket");
        };
        self.shared.place_ticketed(x, make(x.koid.get()), job)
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

    pub fn port_limit(&self, id: ObjId) -> Option<u32> {
        self.shared.port_limit(id)
    }

    pub fn port_running(&self, id: ObjId) -> Option<u32> {
        self.shared.port_running(id)
    }

    pub fn port_gates(&self) -> alloc::sync::Arc<dyn crate::portwait::PortGates> {
        self.shared.port_gates()
    }

    pub(crate) fn port_gate_reset(&self, id: ObjId, limit: u32) {
        self.shared.port_gate_reset(id, limit);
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
        match self.ledger.get() {
            Some(l) => debug_assert!(l.same(jobs), "a registry charges one ledger"),
            None => {
                self.ledger.set_boot(jobs);
                self.shared.bound.store(true, SeqCst);
            }
        }
    }

    /// `bind_ledger` through a shared reference (ORG4: a call holds the registry shared): the host worlds' lazy bind at the first charged creation. The
    /// kernel's registry is bound at boot, so a call there finds it bound.
    pub fn bind_ledger_late(&self, jobs: &crate::job::Jobs) {
        match self.ledger.get() {
            Some(l) => debug_assert!(l.same(jobs), "a registry charges one ledger"),
            None => {
                self.ledger.set_late(jobs);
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
        self.ledger.get()
    }

    /// The most objects that may be live.
    pub fn cap(&self) -> usize {
        self.shared.cap.load(SeqCst)
    }

    /// Set the object cap to `new` unless that is below the objects live and promised, read in the compare-and-swap loop (P26: a cap lowered under objects that
    /// exist would admit nothing and strand the promises); the cap it replaced, or the one that stands when `new` was refused. The test kernels' row that takes a
    /// creating call to the cap with few objects (`debug_stat` 327).
    pub fn set_cap_checked(&self, new: usize) -> usize {
        let mut old = self.shared.cap.load(SeqCst);
        loop {
            if new < self.shared.admitted() {
                return old;
            }
            match self.shared.cap.compare_exchange(old, new, SeqCst, SeqCst) {
                Ok(_) => {
                    // (an admission may have slipped in between the look and the swap: the cap goes back at once, and `new` is refused, the one that stands is `old`; the
                    // transient lowering refuses at worst, and strands nothing: no promise is made against a cap that is below the admitted)
                    if new < self.shared.admitted() {
                        let _ = self.shared.cap.compare_exchange(new, old, SeqCst, SeqCst);
                        return old;
                    }
                    self.shared.clamp_threshold();
                    return old;
                }
                Err(now) => old = now,
            }
        }
    }

    /// Set the backstops (PL8, at boot, before objects exist in numbers): the tables grow as objects are made (`reserve_one`), so a large cap
    /// reserves nothing.
    pub fn set_object_cap(&self, objects: usize) {
        self.shared.cap.store(objects, SeqCst);
        // (the threshold stays below the cap it was made for: a lowered cap, as a test kernel's row sets, is not one that garbage may fill before the next pass)
        self.shared.clamp_threshold();
    }

    /// The number of live objects: the leak counter of the tests.
    /// Every live object's id (for tests and audits; O(slots); in blocks of the stated order, OD227 point 7).
    #[allow(clippy::panic)] // INVARIANT: the tests' and audits' view: out of memory is a panic, as the infallible pushes it replaces; the kernel's report is `try_live_ids`
    pub fn live_ids(&self) -> ChunkVec<ObjId> {
        match self.try_live_ids() {
            Some(v) => v,
            None => panic!("Registry::live_ids: out of memory"),
        }
    }

    /// [`Registry::live_ids`] that is refused rather than aborting: `None` when the heap has no room for the list (a report built on a machine with no memory left
    /// must not panic the kernel, which `live_ids`'s infallible pushes do).
    pub fn try_live_ids(&self) -> Option<ChunkVec<ObjId>> {
        let mut out = ChunkVec::new();
        for i in 0..self.cells.len() {
            if let Some(id) = self.live_at(i) {
                out.try_reserve(1).ok()?;
                out.try_push(id).reserved();
            }
        }
        Some(out)
    }

    /// What every live object holds of its job's queued-data charge, summed by a walk of the live objects (`charged_bytes` of each: a test's and an audit's oracle,
    /// IPK4: there is no counter of it in the registry, nothing in the kernel reads one).
    pub fn queued_bytes_scan(&self) -> usize {
        self.live_ids()
            .iter()
            .filter_map(|&id| self.charged_bytes(id))
            .fold(0usize, usize::saturating_add)
    }

    pub fn live(&self) -> usize {
        self.shared.live()
    }

    /// The live objects and the promised ones not made yet (what the cap limits).
    pub fn admitted(&self) -> usize {
        self.shared.admitted()
    }

    pub fn refs(&self, id: ObjId) -> Option<u32> {
        self.with_slot(id, |s| s.refs)
    }

    /// Take another reference. `false` if the id is not live.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: refs is bounded by the handle quota
    pub fn retain(&self, id: ObjId) -> bool {
        self.with_slot(id, |slot| slot.refs += 1).is_some()
    }

    /// Take another reference **and shade the object in the same hold of its slot's lock** (SW1): for a reference made from an entry copied out of a queue, where the
    /// queue's own count no longer covers the object (a duplicate made from a peeked record). A pass dooms a candidate by compare-and-swap of its mark under this lock
    /// ([`Cx::doom_candidate`]), so either the doom came first and the object is not live here (`false`), or this shade made it live for the pass. `false` if the id is not live.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: refs is bounded by the handle quota
    pub fn retain_shaded(&self, id: ObjId) -> bool {
        self.with_slot(id, |slot| {
            slot.refs += 1;
            self.shared.shade(id);
        })
        .is_some()
    }

    /// Drop a reference; destroy the object, and whatever that frees in turn, when it was the last (ORG1: on the call's own **dying list**; a body that
    /// needs the owner's cleanup waits on it for its payer, `dying_step`). `&self`: the call's answer and list are its own (ORG4).
    pub(crate) fn release_with(&self, c: (&mut Answer, &mut crate::dying::Dying), id: ObjId) {
        self.dy(c.0, c.1, |d, e| {
            d.release(e, id);
            d.pay(e, usize::MAX);
        });
    }

    /// Drop a reference and pay nothing: the object's destruction begins if it was the last, and everything it frees waits on the call's dying list for its
    /// payer (ORG1: `HandleTable::close`, a hot call's references the full path gives back).
    pub(crate) fn release_later_with(&self, c: (&mut Answer, &mut crate::dying::Dying), id: ObjId) {
        self.dy(c.0, c.1, |d, e| d.release(e, id));
    }

    /// Give up the references `ans` holds for the full path to release (`Answer::release`) on `dying`, with no call's section (ORG4: a hot call's end when the call has
    /// no context to finish in, `finish_without_cx`): each object's destruction begins if the reference was the last, and what it frees waits on the list for its
    /// payer (the thread's end, or its next call's end). Allocates nothing. The wakes it collects go into `ans`.
    pub fn release_owed_later(&self, ans: &mut Answer, dying: &mut crate::dying::Dying) {
        while let Some(id) = ans.pop_release() {
            self.release_later_with((&mut *ans, &mut *dying), id);
        }
    }

    /// `release`, but pays no more than `budget` units (the reference given up, the references destroying objects frees in turn, and the bodies finished); what
    /// is left stays on the dying list for `release_step` (T206: a close that frees a chain of thousands is many sections, not one). Returns
    /// true when nothing is left to pay (a body waiting for its owner's cleanup is not: `dying_step`).
    pub(crate) fn release_bounded_with(
        &self,
        c: (&mut Answer, &mut crate::dying::Dying),
        id: ObjId,
        budget: usize,
    ) -> bool {
        self.dy(c.0, &mut *c.1, |d, e| {
            d.release(e, id);
            d.pay(e, budget);
        });
        !c.1.pending()
    }

    /// Pay up to `budget` units of the dying list (see `release_bounded`). True when nothing is left to pay.
    pub(crate) fn release_step_with(
        &self,
        c: (&mut Answer, &mut crate::dying::Dying),
        budget: usize,
    ) -> bool {
        self.dy(c.0, &mut *c.1, |d, e| {
            d.pay(e, budget);
        });
        !c.1.pending()
    }

    /// One slice of the call's payment (ORG1): up to `budget` units of the list, then, once nothing else is left to pay, **one body that needs the owner's
    /// cleanup** in `out`, its slot released. The payer runs the cleanup with **no lock held** and steps again until [`StepOut::more`] is false.
    pub(crate) fn dying_step_with(
        &self,
        c: (&mut Answer, &mut crate::dying::Dying),
        budget: usize,
        out: &mut Option<T>,
    ) -> crate::dying::StepOut {
        self.dy(c.0, c.1, |d, e| d.step(e, budget, out))
    }

    /// The slices of owed references paid since boot (a slice is at most `RELEASE_UNITS` references), by whoever paid them.
    pub fn slices_paid(&self) -> u64 {
        self.shared.slices_paid()
    }

    /// `Shared::dying_owed`: `(references owed, shells outstanding)` over every dying list.
    pub fn dying_owed(&self) -> (u64, u64) {
        self.shared.dying_owed()
    }

    /// What a destruction reaches, built from this registry's own parts, the call's answer and its list: `f` runs over them.
    fn dy<R>(
        &self,
        ans: &mut Answer,
        dying: &mut crate::dying::Dying,
        f: impl FnOnce(&mut crate::dying::Dying, &mut crate::dying::DyEnv<'_, T>) -> R,
    ) -> R {
        self.reach().env(ans, |env| f(dying, env))
    }

    /// Tickets for one object to make next: `reserve_for` with one.
    pub fn reserve_one(&self, t: &mut SlotTickets) -> Result<(), abi::status::Status> {
        self.reserve_for(t, 1)
    }

    /// Tickets for `n` objects made together (a channel or a socket makes two): NO_MEMORY when the cap, counting the promised objects, or the koids
    /// leave no room for them, or the store cannot grow ([`Shared::tickets_take`]). Nothing is held on `Err`. `&self`, no lock (ORG2, K1: the call's
    /// slots are its own, not a vector of the registry's).
    pub fn reserve_for(&self, t: &mut SlotTickets, n: usize) -> Result<(), abi::status::Status> {
        self.shared.tickets_take(t, n)
    }

    /// What is left of a refused call's tickets goes back to the hart's cache (and their admissions).
    pub fn give_back(&self, t: &mut SlotTickets) {
        self.shared.ticket_return(t);
    }

    /// Promise the room of one object to be made later with nothing allocated (`create_promised`): NO_MEMORY when the cap, counting the live and the
    /// promised objects, is reached or the store cannot give a slot. Nothing changes on `Err`. The ticket is the promise's holder's until the object is
    /// made in it ([`Registry::create_promised`]) or given back ([`Registry::unpromise`]).
    pub fn promise(&self) -> Result<SlotTicket, abi::status::Status> {
        let mut t = SlotTickets::new();
        self.shared.tickets_take(&mut t, 1)?;
        // (the admission stays: a promised object is in the admitted count until it is made or given back)
        self.shared.promised.fetch_add(1, SeqCst);
        t.pop().ok_or(abi::status::Status::NoMemory)
    }

    /// Give back a promise that will not be used (its slot goes to the hart's cache; its koid is not used again).
    pub fn unpromise(&self, ticket: SlotTicket) {
        debug_assert!(
            self.promised() > 0,
            "a promise given back that was not made"
        );
        self.shared.cells.give_free(ticket.index);
        self.shared.unpromise();
        self.shared.unadmit(1);
    }

    /// The objects promised and not made yet.
    pub fn promised(&self) -> usize {
        self.shared.promised.load(SeqCst)
    }

    /// Make an object in the room `promise` made (charged to `job` by the caller, as `create_charged`): allocates nothing.
    pub fn create_promised(&self, ticket: SlotTicket, obj: T, job: Option<JobId>) -> ObjId {
        debug_assert!(
            self.promised() > 0,
            "an object made on a promise that was not made"
        );
        // (the admission was the promise's: the object is live as the promise is given up)
        self.shared.unpromise();
        self.shared.place_ticketed(ticket, obj, job)
    }

    /// Has the number of objects in flight grown enough that a pass is due ([`Shared::needs_sweep`])?
    pub fn needs_sweep(&self) -> bool {
        self.shared.needs_sweep()
    }

    /// What the collector's trigger counts ([`Shared::trigger_count`]).
    pub fn trigger_count(&self) -> usize {
        self.shared.trigger_count()
    }

    /// The trigger's mark (OSP6: of the objects in flight).
    pub fn threshold(&self) -> usize {
        self.shared.pass.threshold()
    }

    /// Ask for a pass (KSC6: a trigger only asks; the collector thread, or a creation short of room, begins it): [`Shared::want_pass`]. `&self`, no lock (ORG3).
    pub fn want_pass(&self) -> bool {
        self.shared.want_pass()
    }

    /// Is a pass asked for and not begun?
    pub fn pass_wanted(&self) -> bool {
        self.shared.pass.wanted()
    }

    /// Has garbage outrun the passes? ([`Shared::overdue`].)
    pub fn overdue(&self) -> bool {
        self.shared.overdue()
    }

    /// Can a pass that begins now free anything it could not before? ([`Shared::garbage_possible`].)
    pub fn garbage_possible(&self) -> bool {
        self.shared.garbage_possible()
    }

    /// The memory-pressure trigger (SFU7, OD306): [`Shared::on_pressure`].
    pub fn on_pressure(&self, level: crate::pressure::Level) -> Ask {
        self.shared.on_pressure(level)
    }

    /// The trigger of a refusal (SFU7, OD306): [`Shared::on_refusal`].
    pub fn on_refusal(&self) -> Ask {
        self.shared.on_refusal()
    }

    /// The threshold trigger: [`Shared::collect_due`].
    pub fn collect_due(&self) -> bool {
        self.shared.collect_due()
    }

    /// The trigger of a teardown (KSC6): [`Shared::request_pass_after`].
    pub fn request_pass_after(&self, mark: u64) -> bool {
        self.shared.request_pass_after(mark)
    }

    /// A handle was taken out of a table to go into a message (`HandleTable::remove_for_transfer`): the object may now be held only by queues, so a cycle
    /// can have just become garbage. Counts as a garbage-making event.
    pub fn note_transfer(&self) {
        self.shared.note_transfer();
    }

    /// The objects the last pass that ended freed (0: none, or it ended unfinished).
    pub fn last_freed(&self) -> usize {
        self.shared.pass.last_freed()
    }

    /// What a creating call that is refused for want of room does next ([`Shared::room_step`]).
    pub fn room_step(&self, w: &mut RoomWait, short: bool) -> RoomStep {
        self.shared.room_step(w, short)
    }

    /// Is a sweep or a pass in progress (the phase word)?
    pub fn sweep_active(&self) -> bool {
        self.shared.phase() != Phase::Idle
    }

    /// The number of the last sweep begun (0 before the first): with [`Registry::request_pass_after`], what lets several teardowns share the passes that begin after their drains.
    pub fn sweep_epoch(&self) -> u64 {
        self.shared.epoch()
    }

    /// Mark `id` reached if a sweep runs and it is not marked yet: the write barrier ([`Shared::shade`]), grey for the marker to find (ORG3, P21: the mark word
    /// is the only shared state, written by compare-and-swap; the marker's own work list is the marker's). A no-op when no sweep runs or `id` is not a live object.
    pub fn shade(&self, id: ObjId) {
        self.shared.shade(id);
    }

    /// What the registry's pass or sweep reaches with no owner ([`Reach`]): its shared part, timers, ledger and credit bracket.
    pub fn reach(&self) -> Reach<'_, T> {
        Reach {
            shared: &self.shared,
            timers: &self.timers,
            ledger: self.ledger.get(),
            bracket: self.bracket,
        }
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

    /// The debug kernel's check of the wake chains ([`crate::obsrec::ChainWatch`]), installed at boot while the registry is the only owner of its shared
    /// part; a no-op when it is not.
    pub fn set_chain_watch(&mut self, w: &'static dyn crate::obsrec::ChainWatch) {
        let owner = alloc::sync::Arc::get_mut(&mut self.shared);
        debug_assert!(
            owner.is_some(),
            "the wake check is installed before the registry is shared"
        );
        if let Some(s) = owner {
            s.recs.set_chain_watch(w);
        }
    }

    /// What a collector's unit over this registry reaches: [`Reach`], the caller's dying list and answer (the host's worlds step a pass or a sweep with a
    /// section's, as a call does; the kernel's collector brings its own list and answer, with no registry).
    pub fn collecting<R>(
        &self,
        c: (&mut Answer, &mut crate::dying::Dying),
        f: impl FnOnce(&mut Cx<'_, T>) -> R,
    ) -> R {
        let reach = self.reach();
        f(&mut Cx {
            reach: &reach,
            dying: c.1,
            ans: c.0,
        })
    }

    /// Is the lift wanted now ([`Shared::lift_wanted`])?
    pub fn lift_wanted(&self, level: crate::pressure::Level) -> bool {
        self.shared.lift_wanted(level)
    }

    /// What the collector's lift waits for: [`Shared::lift_asks`].
    pub fn lift_asks(&self) -> u64 {
        self.shared.pass.lift_asks()
    }
}

/// The job ledger of a registry (`Registry::bind_ledger`): bound once. The kernel binds at boot, before any call, through `&mut` (a plain field); a host world
/// binds at its first charged creation, through a shared reference (the standard library's once cell, which the kernel's build does not have).
struct LedgerSlot {
    #[cfg(feature = "std-cells")]
    cell: std::sync::OnceLock<crate::job::Jobs>,
    #[cfg(not(feature = "std-cells"))]
    jobs: Option<crate::job::Jobs>,
}

#[cfg(feature = "std-cells")]
extern crate std;

impl LedgerSlot {
    fn new() -> LedgerSlot {
        LedgerSlot {
            #[cfg(feature = "std-cells")]
            cell: std::sync::OnceLock::new(),
            #[cfg(not(feature = "std-cells"))]
            jobs: None,
        }
    }

    fn get(&self) -> Option<&crate::job::Jobs> {
        #[cfg(feature = "std-cells")]
        {
            self.cell.get()
        }
        #[cfg(not(feature = "std-cells"))]
        {
            self.jobs.as_ref()
        }
    }

    fn set_boot(&mut self, jobs: &crate::job::Jobs) {
        #[cfg(feature = "std-cells")]
        {
            let _ = self.cell.set(jobs.clone());
        }
        #[cfg(not(feature = "std-cells"))]
        {
            self.jobs = Some(jobs.clone());
        }
    }

    /// Bind through a shared reference: only the host's cell can; the kernel's registry is bound at boot, so this is not reached there.
    fn set_late(&self, jobs: &crate::job::Jobs) {
        #[cfg(feature = "std-cells")]
        {
            let _ = self.cell.set(jobs.clone());
        }
        #[cfg(not(feature = "std-cells"))]
        {
            let _ = jobs;
            debug_assert!(false, "the kernel's registry is bound at boot");
        }
    }
}

/// What a pass or a sweep reaches, with no owner of the registry (ORG3, OD316 exception 2): the registry's shared part (the cells, the barrier,
/// the pass words), its timers, and the ledger a destroyed object's credit goes to with the bracket it is made in. All shared references: the collector
/// runs over these under its own lock, and a host world builds one from its registry ([`Registry::reach`]).
pub struct Reach<'a, T: Object> {
    pub shared: &'a Shared<T>,
    pub timers: &'a crate::timer::TimerSet,
    pub ledger: Option<&'a crate::job::Jobs>,
    pub bracket: Option<fn(&mut dyn FnMut())>,
}

impl<T: Object> Clone for Reach<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: Object> Copy for Reach<'_, T> {}

impl<'a, T: Object> Reach<'a, T> {
    /// What a destruction reaches (the credit made at once, a pressure object leaving its job's list), over this reach and the caller's answer: `f` runs
    /// over them. (`Registry::dy`'s environment, built from shared references.)
    pub fn env<R>(
        &self,
        ans: &mut Answer,
        f: impl FnOnce(&mut crate::dying::DyEnv<'_, T>) -> R,
    ) -> R {
        let ledger = self.ledger;
        let bracket = self.bracket;
        let credit =
            |job: JobId, bytes: usize, record: u64| credit_now(ledger, bracket, job, bytes, record);
        let unlist = |job: JobId, id: ObjId| {
            if let Some(l) = ledger {
                l.pressure_remove(job, id);
            }
        };
        // (KLIM10: a job's exception channel whose user end closed is pushed on the job heads' stack, so the reap costs the closes; no ledger, no jobs)
        let shared = self.shared;
        let watch_told = |kind: usize, tag: u64| {
            if let (CLOSE_JOB_EXC, Some(l), Ok(index)) = (kind, ledger, u32::try_from(tag)) {
                let _ = l.heads().note_closed(JobId::from_index(index));
            }
            // (AVR1: a pager whose request channel lost its reader is listed for the close's own payer)
            if let (CLOSE_PAGER, Ok(index)) = (kind, u32::try_from(tag)) {
                let _ = shared.pager_dead_note(index);
            }
        };
        let mut env = crate::dying::DyEnv {
            shared: self.shared,
            timers: self.timers,
            ans,
            credit: &credit,
            unlist: &unlist,
            watch_told: &watch_told,
        };
        f(&mut env)
    }
}

/// A pass's or a sweep's working set (ORG3): what it reaches ([`Reach`]), the dying list its destructions are begun on and the answer their wakes go to. The
/// collector thread brings its own (the thread's list, a fitted answer); a creating call's `help` round brings the caller's.
pub struct Cx<'a, T: Object> {
    pub reach: &'a Reach<'a, T>,
    pub dying: &'a mut crate::dying::Dying,
    pub ans: &'a mut Answer,
}

impl<T: Object> Cx<'_, T> {
    /// The registry's shared part.
    pub fn shared(&self) -> &Shared<T> {
        self.reach.shared
    }

    /// Pay up to `budget` units of the dying list (the references a pass's freeing left owed, T206). True when nothing is left to pay.
    pub fn release_step(&mut self, budget: usize) -> bool {
        let Cx { reach, dying, ans } = self;
        reach.env(ans, |e| {
            dying.pay(e, budget);
        });
        !dying.pending()
    }

    /// Doom the in-flight collector's candidate in slot `index` (OSP6, the pass of `epoch`): under its lock, the mark taken from `epoch | CAND` (one
    /// compare-and-swap: a barrier that made it live first keeps it), the object taken out and the slot's generation moved on; then its destruction begins
    /// as a last reference's does (`Dying::begin`: credit, bindings, the observers and a port's queue), its peer is told, and the references its queue
    /// held are paid by the dying list (ORG1): each leaves the queues and is released, those to fellow candidates too (one that is doomed
    /// after finds the release stale, or is destroyed by it first and then skipped here). `None` when the slot held no candidate (or a dying object's body:
    /// no count).
    pub(crate) fn doom_candidate(&mut self, index: u32, epoch: u64) -> Option<()> {
        let cand = epoch | CAND;
        let shared = self.reach.shared;
        let cells = shared.cells();
        let (id, taken) = at_in(cells, index, |slot| {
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
        shared.infl_reset(index);
        self.destroy_doomed(id, taken);
        Some(())
    }

    /// The destruction of an object a pass doomed (its count is not 0: the sweep took it out of its slot, `take_out`): begun on the dying list, its
    /// peer told. A frame of its own (KT13).
    #[inline(never)]
    fn destroy_doomed(&mut self, id: ObjId, taken: Taken<T>) {
        let peer = taken.0.peer();
        let mut taken = Some(taken);
        let Cx { reach, dying, ans } = self;
        reach.env(ans, |e| {
            dying.begin(e, id, &mut taken);
            if let Some(peer) = peer {
                dying.tell_peer(e, peer);
            }
        });
    }

    /// Destroy the object in slot `index` as the sweep does: the slot emptied in one take of its lock (its object, its charge and its generation), then its
    /// destruction begun on the dying list, which pays the references it held (to survivors: given back; to doomed objects: moot, their
    /// generation moved), and its peer told.
    pub(crate) fn doom_slot(&mut self, index: u32) {
        let shared = self.reach.shared;
        let epoch = shared.epoch();
        let Some((id, taken)) = at_in(shared.cells(), index, |slot| {
            // (a body whose count went to 0 meanwhile is a dying object's: its destroyer's)
            if !slot.is_live() {
                return None;
            }
            // (a slot freed by count and made again since it was found white holds an object born marked: not this sweep's to free)
            if self.reach.shared.reached(index, epoch) {
                return None;
            }
            let id = ObjId {
                index,
                gen: slot.gen,
            };
            Some((id, take_out(slot)))
        })
        .flatten() else {
            return;
        };
        shared.infl_reset(index);
        self.destroy_doomed(id, taken);
    }
}

impl<T: Object> Shared<T> {
    /// What the collector's trigger counts (OSP6, OD324): the objects with a reference in a queued message (garbage that counting cannot free is
    /// always among them: a cycle is closed only through queues), or, under the negative control `fault-collect-live-trigger`, KSC6's live objects.
    pub fn trigger_count(&self) -> usize {
        if LIVE_TRIGGER {
            self.live()
        } else {
            self.inflight()
        }
    }

    /// Has the trigger's count passed the threshold of the last pass?
    pub fn needs_sweep(&self) -> bool {
        self.trigger_count() > self.pass.threshold()
    }

    /// The trigger's mark after a pass (OD37 as OSP6 has it): twice what the trigger counts, at least `SWEEP_MIN`, never so close to the cap that every
    /// creation asks while the objects are all reachable (the promised objects take their room from the cap too: T257). The collector's, under its lock.
    pub(crate) fn reset_threshold(&self) {
        let t = SWEEP_MIN.max(self.trigger_count().saturating_mul(2)).min(
            self.cap
                .load(SeqCst)
                .saturating_sub(4)
                .saturating_sub(self.promised.load(SeqCst)),
        );
        self.pass.set_threshold(t);
    }

    /// Keep the threshold below the cap it was made for (boot, a test kernel's lowered cap).
    pub(crate) fn clamp_threshold(&self) {
        let t = self.pass.threshold().min(
            self.cap
                .load(SeqCst)
                .saturating_sub(4)
                .saturating_sub(self.promised.load(SeqCst)),
        );
        self.pass.set_threshold(t);
    }

    /// Is a pass asked for and not begun?
    pub fn pass_wanted(&self) -> bool {
        self.pass.wanted()
    }

    /// Ask for a pass (KSC6: a trigger only asks): one atomic store, no lock. True when the asking is new, so the caller wakes the collector **after its
    /// locks** (a request already made has woken it, and a pass that has not begun yet will cover this one too: the collector clears the flag with a swap in
    /// the step that begins a pass, so a request stored before that swap is covered by the pass and one after it stays for the next).
    pub fn want_pass(&self) -> bool {
        self.pass.want()
    }

    /// Has garbage outrun the passes? (the count has passed half as much again as the threshold the last pass left: the collector is lifted above the ordinary threads until a pass ends, KSC6, OD301.)
    pub fn overdue(&self) -> bool {
        let th = self.pass.threshold();
        self.trigger_count() > th.saturating_add(th / 2)
    }

    /// Can a pass that begins now free anything it could not before? Garbage is made only by an event (a reference dropped while its object lives on, a handle
    /// moved into a message), and a pass that began after the last one has seen all the garbage there is; so a pass is worth asking for exactly when an event
    /// came after the latest pass began (SFU7: the triggers that ask for want of memory ask only then, so a caller that is refused over and over, or a machine
    /// that stays short of memory with nothing to collect, does not keep the collector running).
    pub fn garbage_possible(&self) -> bool {
        self.events() != self.pass.began_at()
    }

    /// The memory-pressure trigger (SFU7, OD306), called in a section of a creating call and where the pressure level is brought to the objects: at LOW or CRITICAL
    /// (the levels memd reads, `pressure::Level`; no frame-count threshold of its own) a pass is asked for if garbage may exist, and at CRITICAL (a refusal is close) the
    /// collector is lifted as well. LOW only asks: the machine has time, and the thread at its background priority runs the pass when a hart has nothing better to do.
    pub fn on_pressure(&self, level: crate::pressure::Level) -> Ask {
        if level == crate::pressure::Level::Normal {
            return Ask::default();
        }
        self.ask_and_lift(level == crate::pressure::Level::Critical)
    }

    /// The trigger of a refusal (SFU7, OD306): `vmo_create`, `process_create`, `thread_spawn`, `job_create` and a `channel_write` against a job's queue limit answer QUOTA or
    /// NO_MEMORY at once and wait for nothing; called in the section that refused the call, it asks for a pass (if garbage may exist) and asks for the collector to be
    /// lifted, so the caller's retry meets what the pass freed. **Does no sweep work.**
    pub fn on_refusal(&self) -> Ask {
        self.ask_and_lift(true)
    }

    /// Is the lift wanted now? (The collector thread asks, at the start of each unit, and sets its own priority from the answer: [`crate::collect::Boost`].) Yes
    /// when a lift was asked for that no pass that began after it has ended, **and** a pass is asked for or running (a request nobody's pass can serve ends the
    /// lift), or when garbage has outrun the passes (`overdue`) or memory is CRITICAL, unless the last pass freed nothing.
    pub fn lift_wanted(&self, level: crate::pressure::Level) -> bool {
        (self.pass.lift_pending() && (self.pass.wanted() || self.sweep_active()))
            || (!self.pass.unproductive()
                && (self.overdue() || level == crate::pressure::Level::Critical))
    }

    /// The common rule: a pass is asked for only when an event came after the latest pass began; the collector is asked to lift (if `lift`) when there is a pass to hurry,
    /// that is one asked for or **already running** (a pass that began before the request is not hurried by asking for another), unless the last pass freed nothing.
    /// The ask is one atomic add (`Words::ask_lift`); the collector thread alone sets its priority (ORG3, P11).
    fn ask_and_lift(&self, lift: bool) -> Ask {
        let possible = self.garbage_possible();
        let running = self.sweep_active() || self.pass.wanted();
        if !possible && !running {
            return Ask::default();
        }
        let lift = lift && !self.pass.unproductive();
        // (the lift's ask before the pass's: a pass that begins after this request's `want` has the ask among those it serves)
        if lift {
            self.pass.ask_lift();
        }
        let wake = possible && self.want_pass();
        Ask { wake, lift }
    }

    /// The threshold trigger (called by a creating call): garbage may have piled up when the count has passed the threshold of the
    /// last pass (`max(live * 2, SWEEP_MIN)` of its end, kept below the cap, OD37), and no pass runs (a running one resets the threshold when it ends). Asks for a
    /// pass; true when the caller must wake the collector. **Does no sweep work.**
    pub fn collect_due(&self) -> bool {
        self.phase() == Phase::Idle && self.needs_sweep() && self.want_pass()
    }

    /// The trigger of a teardown (KSC6): `mark` is [`Registry::sweep_epoch`] read in the section that finished the drain of the dying process's handles. A pass that
    /// began after it has the handles no longer among its roots and covers the teardown; otherwise one is asked for (an older pass, running or not, does not
    /// cover it). True when the caller must wake the collector. **Does no sweep work and waits for nothing** (the process ends; the pass is the collector's).
    pub fn request_pass_after(&self, mark: u64) -> bool {
        self.epoch() <= mark && self.want_pass()
    }

    /// What a creating call that is refused for want of room does next (KSC6, OD297 layer 4): `short` says whether this refusal was for room (`take_short`).
    /// A call is made again after a pass that **began after its shortage** has ended and freed nothing, or when nothing has been dropped since a pass began (a pass
    /// cannot free what no drop made garbage). Until then it waits, and the kernel makes the call again after a preemption point; each round it does at most one
    /// bounded slice of the pass (`room_wait` in the kernel). **P10 (ORG3)**: the pass's results are read once each, in the order `events`, `unfinished`,
    /// `ended_at`, `last_freed`, and the call decides from those values: a pass that ends between the loads makes it wait one more round, never answer early.
    pub fn room_step(&self, w: &mut RoomWait, short: bool) -> RoomStep {
        if !short {
            return RoomStep::Answer;
        }
        let seen = self.events();
        let r = self.pass.results();
        // (a pass that ended unfinished, for want of memory, is not a pass that looked at everything: the call is answered, NO_MEMORY being true)
        if !w.started {
            w.started = true;
            w.unfinished_seen = r.unfinished as u32;
        }
        if r.unfinished as u32 != w.unfinished_seen {
            return RoomStep::Answer;
        }
        match w.covered_by {
            // the first refusal: wait for a pass that began after the last drop, unless one has already
            RoomWait::NONE => {
                if r.ended_at >= seen {
                    return RoomStep::Answer;
                }
            }
            target => {
                if r.ended_at < target {
                    // (the pass has not ended: still waiting)
                    self.want_pass();
                    return RoomStep::Wait;
                }
                // a pass that began after the shortage has ended and the call was refused again: answer if it freed nothing, if a new pass could free
                // nothing more, or if the call has been through its share of passes
                w.passes = w.passes.saturating_add(1);
                if r.last_freed == 0 || r.ended_at >= seen || w.passes >= ROOM_PASSES {
                    return RoomStep::Answer;
                }
            }
        }
        w.covered_by = seen;
        self.want_pass();
        RoomStep::Wait
    }

    /// An in-flight collector's pass begins (OSP6, `collect::Pass::begin`): a new epoch, the phase that turns the barrier to the pass's, and the
    /// bookkeeping of a sweep's begin (what asked before this moment is covered by it). False when a pass of either kind runs. The collector's, under its lock.
    pub(crate) fn inflight_begin(&self) -> bool {
        if self.phase() != Phase::Idle {
            return false;
        }
        // (the epoch first, then the phase: a barrier that sees the phase compares marks with this epoch)
        self.epoch.fetch_add(1, SeqCst);
        self.pass_begins();
        self.set_phase(Phase::Inflight);
        // (a barrier of the last pass that saw its epoch is finished before the stale stack is dropped: one that counted itself in `pending` before this
        // look is waited for, and one that did after finds the new epoch after its swap and does not push. Barriers are a few instructions with
        // preemption off; none of this pass can push yet, its gather not having marked a candidate)
        let mut spins = 0u64;
        while self.pending.load(SeqCst) != 0 {
            crate::sync::spin_loop();
            spins = spins.wrapping_add(1);
            debug_assert!(spins < 1 << 32, "a barrier never finished");
        }
        let _ = self.take_greys();
        true
    }

    /// A pass or a sweep begins (KSC6): whatever asked for one before this moment is covered by it (the flag is cleared **with a swap**, in the step that begins
    /// the pass: a request stored before it is covered, one stored after it stays for the next), and the events it will see are noted.
    pub fn pass_begins(&self) {
        let _ = self.pass.take_wanted();
        self.pass.set_began_at(self.events());
        self.pass.begin_lift();
    }

    /// An in-flight collector's pass ended, having freed `freed` objects: the threshold reset from what is in flight now, the phase back to idle, the
    /// pass's coverage noted (`pass_ended`).
    pub(crate) fn inflight_end(&self, freed: usize) {
        self.reset_threshold();
        self.set_phase(Phase::Idle);
        self.pass_ended(freed);
    }

    /// A pass finished, having freed `freed` objects: the events it covered are covered, and a creation that waited for it may answer if the retry fails again. (A pass
    /// that ended unfinished for want of memory, T177, covers nothing: it only counts, in `unfinished`.)
    pub fn pass_ended(&self, freed: usize) {
        self.pass.ended(freed);
    }

    /// A creating call's round could not be made for want of memory (T177): the calls waiting for a pass are answered, and no pass's state is touched.
    pub fn round_unmade(&self) {
        self.pass.round_unmade();
    }

    /// A pass ended unfinished (T177): it saw nothing through, so the events it began at are not covered (`garbage_possible` stays true), and it earns no lift.
    pub fn pass_unfinished(&self) {
        self.pass.unfinished_end();
    }
}

/// A destroyed charged object's credit, given to its job at once (LGS3, OD342: the ledger takes no lock for it, so a destruction under a slot's lock or none
/// credits in place). A charged object is made only with a ledger bound (`bind_ledger`). `bracket`: where the credit is made (`bind_ledger_bracket`). A
/// frame of its own (KT13).
#[inline(never)]
fn credit_now(
    ledger: Option<&crate::job::Jobs>,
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
        if let Some(counted) = s.binds.as_mut().and_then(|b| b.remove(&(port, slot))) {
            s.watchers = s.watchers.saturating_sub(1);
            // (exact: a counted binding that leaves takes its unit of `thr`, so a long-lived uncounted binding is not cascaded for a count that is gone)
            if counted {
                s.thr = s.thr.saturating_sub(1);
            }
            if s.watchers == 0 {
                s.thr = 0;
            }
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
        && o.shell_units() == 0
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
///   the port count, the slot retired and the live count lowered (`Shared::release_slot`), and a timer out of its queue;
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
        // (a call on another hart that resolved the handle before this close can still post between this look and the take: the port is then freed inline with at
        // most that many slots more, bounded by the harts and not by the caller: KW1 holds)
        // (IPK4: a port with more slots than `INLINE_PORT_SLOTS` is freed in slices by the dying list, the full path's: its slots are not a hot close's work)
        if o.is_port() && port_is_big::<T>(cells, id) {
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

/// Does the port `id` (its slot's lock held by the caller; the second lock comes after it) hold more slots than a close frees inline? (A frame of its own: KT13.)
#[inline(never)]
fn port_is_big<T: Object>(cells: &dyn SlotCells<T>, id: ObjId) -> bool {
    let mut big = false;
    cells.with_qcell(id.index, &mut |c| {
        big = T::q_units(&c.q) > crate::dying::INLINE_PORT_SLOTS;
    });
    big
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
    v.with_pair_settled(id, Some(peer), |cx, a, b| {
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
            o.peer_destroyed(cx.shared.lent_wanted(peer));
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
    let credit = job.map(|j| {
        (
            j,
            obj.charged_bytes().saturating_add(T::q_charged(&q)),
            obj.record_bytes(),
        )
    });
    shared.release_slot(id.index, retire);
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
/// full path brings the section's ([`Section`]), a converted call its own. The methods that settle or destroy (and so wake, note a removed handle or
/// owe a reference) are this type's; the rest are the registry's, reached by deref.
pub struct ObjsCx<'a, T: Object> {
    pub(crate) reg: &'a Registry<T>,
    pub(crate) sec: &'a mut crate::observe::Section,
}

impl<'a, T: Object> ObjsCx<'a, T> {
    /// The registry, shared (what the read-only calls take: no further borrow of the answer).
    pub fn registry(&self) -> &Registry<T> {
        self.reg
    }

    /// The registry, for as long as this context's own borrow of it (not tied to a borrow of the context: what a creation's room is made from before the call's locks).
    pub fn registry_for_call(&self) -> &'a Registry<T> {
        self.reg
    }

    /// A registry over a section's answer.
    pub fn new(reg: &'a Registry<T>, sec: &'a mut crate::observe::Section) -> Self {
        ObjsCx { reg, sec }
    }

    /// The same registry and answer, for a shorter borrow (what a context struct holding a `Kobjs` by value is built from).
    pub fn reborrow(&mut self) -> ObjsCx<'_, T> {
        ObjsCx {
            reg: self.reg,
            sec: &mut *self.sec,
        }
    }

    /// What a unit of the collector works over (the registry's shared parts, its dying list, this answer): `f` runs over it.
    pub fn collecting<R>(&mut self, f: impl FnOnce(&mut Cx<'_, T>) -> R) -> R {
        let (reg, c) = self.parts();
        reg.collecting(c, f)
    }

    /// A whole-graph sweep from `roots`, run to its end with a sweep state of its own (the host worlds' reference model: the kernel's collector keeps its
    /// state under its own lock, [`crate::sweep::Sweep`]); the objects it freed.
    pub fn sweep(&mut self, roots: &[ObjId]) -> usize {
        let mut sweep = crate::sweep::Sweep::new();
        let (reg, c) = self.parts();
        reg.collecting(c, |cx| sweep.sweep(cx, roots))
    }

    /// The registry, and the call's answer and dying list apart from it (split borrows).
    pub fn parts(&mut self) -> (&Registry<T>, (&mut Answer, &mut crate::dying::Dying)) {
        (self.reg, (&mut self.sec.ans, &mut self.sec.dying))
    }

    /// Note that a creation was refused for want of room that garbage may hold (the cap, a job's objects or kernel bytes: not a full handle table): the
    /// **call's** note (ORG4, K25: in its section, so two calls at once never read each other's), read by `take_short`.
    pub fn note_short(&mut self) {
        self.sec.short = true;
    }

    /// Read and clear the call's shortage note.
    pub fn take_short(&mut self) -> bool {
        core::mem::take(&mut self.sec.short)
    }

    /// Clear the call's shortage note (before a creating call, so that a refusal an earlier call made does not count for this one).
    pub fn clear_short(&mut self) {
        self.sec.short = false;
    }

    /// Install `d` as the call's list and get the one that was there (the host tests' two callers over one section: a section's list is its call's, ORG4).
    /// The negative control `fault-dying-shared` keeps one list for every caller: an empty list is not put back.
    pub fn install_dying(&mut self, d: crate::dying::Dying) -> crate::dying::Dying {
        #[cfg(feature = "fault-dying-shared")]
        if d.is_empty() {
            return self.sec.dying; // (a copy: the list stays where it is)
        }
        core::mem::replace(&mut self.sec.dying, d)
    }

    /// The call's dying list (see `Section::dying`).
    pub fn dying(&self) -> &crate::dying::Dying {
        &self.sec.dying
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
        self.reg
            .release_with((&mut self.sec.ans, &mut self.sec.dying), id)
    }

    /// Drop a reference and pay nothing: the object's destruction begins if it was the last, and everything it frees waits on the installed dying list for its
    /// payer (ORG1: `HandleTable::close`, a hot call's references the full path gives back).
    pub fn release_later(&mut self, id: ObjId) {
        self.reg
            .release_later_with((&mut self.sec.ans, &mut self.sec.dying), id)
    }

    /// `release`, but pays no more than `budget` units; what is left stays on the installed dying list for `release_step` (T206). True when nothing is
    /// left to pay.
    pub fn release_bounded(&mut self, id: ObjId, budget: usize) -> bool {
        self.reg
            .release_bounded_with((&mut self.sec.ans, &mut self.sec.dying), id, budget)
    }

    /// Pay up to `budget` units of the installed dying list (see `release_bounded`). True when nothing is left to pay.
    pub fn release_step(&mut self, budget: usize) -> bool {
        self.reg
            .release_step_with((&mut self.sec.ans, &mut self.sec.dying), budget)
    }

    /// One slice of the call's payment (ORG1): see [`Registry::dying_step_with`]. The payer runs the cleanup with **no lock held** and steps again until
    /// [`crate::dying::StepOut::more`] is false.
    pub fn dying_step(&mut self, budget: usize, out: &mut Option<T>) -> crate::dying::StepOut {
        self.reg
            .dying_step_with((&mut self.sec.ans, &mut self.sec.dying), budget, out)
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
                out.try_push(o).reserved();
            }
            if !step.more {
                break;
            }
        }
        out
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

/// A registry with its section answer, owned together: what a holder of the whole state keeps (the kernel's user state) and what a host test's world is (ORG1, K22). It
/// observes from the start (WOB2). [`Owned::cx`] is the registry with the answer, for the calls.
pub struct Owned<T: Object> {
    pub reg: Registry<T>,
    pub sec: crate::observe::Section,
    /// The collector's state (ORG3): a host world's one collector, beside its registry. The kernel's is a state of its own, under its own lock, not this.
    pub col: crate::collect::Collector,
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
            col: crate::collect::Collector::new(),
        };
        if o.cx().obs_enable().is_err() {
            panic!("the object registry's first room");
        }
        o
    }

    /// The registry over the section's answer.
    pub fn cx(&mut self) -> ObjsCx<'_, T> {
        ObjsCx::new(&self.reg, &mut self.sec)
    }

    /// What a unit of the collector works over (the registry's shared parts, its dying list, the section's answer): `f` runs over it. For a host that keeps
    /// its own pass or sweep state.
    pub fn collecting<R>(&mut self, f: impl FnOnce(&mut Cx<'_, T>) -> R) -> R {
        let Owned { reg, sec, .. } = self;
        reg.collecting((&mut sec.ans, &mut sec.dying), f)
    }

    /// Pay up to `budget` units of the references the destructions left owed (the dying list); true when none is left.
    pub fn release_step(&mut self, budget: usize) -> bool {
        self.collecting(|cx| cx.release_step(budget))
    }

    /// Begin a pass of the in-flight collector over this world's registry ([`crate::collect::Pass::begin`]).
    pub fn pass_begin(&mut self) -> bool {
        let Owned { reg, sec, col } = self;
        reg.collecting((&mut sec.ans, &mut sec.dying), |cx| col.pass.begin(cx))
    }

    /// One slice of the running pass ([`crate::collect::Pass::step`]).
    pub fn pass_step(&mut self, budget: usize) -> SweepStep {
        let Owned { reg, sec, col } = self;
        reg.collecting((&mut sec.ans, &mut sec.dying), |cx| {
            col.pass.step(cx, budget)
        })
    }

    /// Start a whole-graph sweep from `roots`: false if a pass or a sweep runs ([`crate::sweep::Sweep::begin`]).
    pub fn sweep_begin(&mut self, roots: &[ObjId]) -> bool {
        self.col.sweep.begin(self.reg.shared(), roots)
    }

    /// Start a sweep whose roots are shaded by the caller ([`crate::sweep::Sweep::begin_pending`]).
    pub fn sweep_begin_pending(&mut self) -> bool {
        self.col.sweep.begin_pending(self.reg.shared())
    }

    /// Shade a root of the running sweep.
    pub fn sweep_root(&mut self, id: ObjId) {
        self.col.sweep.shade_root(self.reg.shared(), id);
    }

    /// Every root has been shaded.
    pub fn sweep_roots_done(&mut self) {
        self.col.sweep.roots_done();
    }

    /// Are the roots of the running sweep still being shaded?
    pub fn roots_are_pending(&self) -> bool {
        self.col.sweep.roots_are_pending()
    }

    /// One slice of the whole-graph sweep ([`crate::sweep::Sweep::step`]).
    pub fn sweep_step(&mut self, budget: usize) -> SweepStep {
        let Owned { reg, sec, col } = self;
        reg.collecting((&mut sec.ans, &mut sec.dying), |cx| {
            col.sweep.step(cx, budget)
        })
    }

    /// A whole sweep from `roots` ([`crate::sweep::Sweep::sweep`]): the objects it freed.
    pub fn sweep(&mut self, roots: &[ObjId]) -> usize {
        let Owned { reg, sec, col } = self;
        reg.collecting((&mut sec.ans, &mut sec.dying), |cx| {
            col.sweep.sweep(cx, roots)
        })
    }
}

#[cfg(feature = "std-cells")]
impl<T: Object> Default for Owned<T> {
    fn default() -> Self {
        Owned::new()
    }
}
