//! The job heads (JBO1, OD336 (3)): one head per job slot of the ledger (`MAX_JOBS`, by `JobId::index`), made with the ledger and kept outside it and
//! outside any lock. A head holds what a holder of a job reads with no lock: the job's one object, its parent, and `direct`, the count that keeps the
//! object alive while the job has processes or live child job objects (Zircon's rule: the object is the job).
//!
//! | Field | Written | Read |
//! |---|---|---|
//! | `obj` | set when the job's object is made, cleared at its destruction, both under the ledger lock (`Jobs::object_made`, `Jobs::object_gone`) | with no lock by a holder that keeps the object alive; under the ledger lock by a scan that holds nothing |
//! | `parent` | `Jobs::create`, under the ledger lock, before the record is reachable | with no lock by any holder of a use of the record or of a descendant's |
//! | `direct` | [`JobHeads::up`] and [`JobHeads::down`] | with no lock |
//! | `exc_state` (JBO2) | under the job object's `OBJ`, in the take that changes its exception channel end (`ipc::JobObj::exc`), or by the object's destroyer, which owns the dead body | with no lock |
//!
//! A head is reset when its record is freed (`Jobs::release`, under the ledger lock). **The reader rule:** a lock-free reader of `obj` holds the object
//! alive at the time of the read: a resolved handle to it (under the table's `HT`), a process in the job or below it (in a `direct` on the line), or a
//! live child job object. So no lock-free read races the writes: the set precedes the object's first handle, and the clear follows its last holder.
//!
//! **The structure reference.** While `direct > 0` the object holds one counted reference on itself (OS-ARCHITECTURE 5.1: an object is destroyed when
//! its last handle and its last kernel reference are gone). The 0 -> 1 step takes a counted reference first, from something that keeps the object alive
//! (the caller's handle, under its table's `HT`, or a reference the kernel holds for good), and only then adds; so a 1 -> 0 that releases the old
//! structure reference meanwhile cannot take the count of references to zero (the counts are counts: their order does not matter).
//!
//! **The exception channel mirror (JBO2, Q-JOBEXC (b)).** The kernel's end of a job's exception channel is the job object's (`ipc::JobObj::exc`, under
//! its `OBJ`); `exc_state` bit 0 says the job has one, so a spawn counts the levels that cover its thread and a fault skips a level with none with no lock
//! at all. Bits 1 to 63 are reserved (OLF4's install serial). [`JobHeads::with_channel`] counts the jobs with bit 0 set (the fault path's "no job has a
//! channel" test): it is raised before a bit is set and lowered after one is cleared, so it is never below the number of bits set.

use crate::job::{JobId, MAX_JOBS};
use crate::object::ObjId;
use crate::sync::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use alloc::vec::Vec;

/// One job's head (see the module comment).
pub struct JobHead {
    /// The object's slot index plus one (0: the job has no object).
    obj_index: AtomicU32,
    /// The object's generation (meaningful only while `obj_index` is not 0: generation 0 is a valid generation).
    obj_gen: AtomicU64,
    /// The parent's index plus one (0: none, the root, or a free slot).
    parent: AtomicU32,
    /// The job's own processes (from their admission to the end of their teardown) and its live child job objects.
    direct: AtomicU64,
    /// JBO2: bit 0, the job's object holds an exception channel end (`EXC_CHANNEL`); bits 1 to 63 reserved (OLF4).
    exc_state: AtomicU64,
}

/// `exc_state`'s bit 0: the job's object holds the kernel's end of an exception channel.
const EXC_CHANNEL: u64 = 1;

impl JobHead {
    fn new() -> JobHead {
        JobHead {
            obj_index: AtomicU32::new(0),
            obj_gen: AtomicU64::new(0),
            parent: AtomicU32::new(0),
            direct: AtomicU64::new(0),
            exc_state: AtomicU64::new(0),
        }
    }
}

/// What the caller of [`JobHeads::up`] did when asked for a counted reference to the job's object (the slow step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// A counted reference was taken: it becomes the structure reference, or is given back through `release` when another creation made one first.
    Retained,
    /// The job has no object (a host world's job made with no object; never a job of the running kernel, whose root object is made in `fresh_state`,
    /// before its first process, and every other job's object with the job): `direct` counts with no reference to keep.
    NoObject,
    /// The object could not be retained (the name the caller resolved is gone): nothing is counted, the creation is refused.
    Gone,
}

/// The table of heads, one per ledger slot.
pub struct JobHeads {
    heads: Vec<JobHead>,
    /// JBO2: how many jobs have `exc_state` bit 0 set (never fewer: see the module comment).
    with_channel: AtomicUsize,
}

impl Default for JobHeads {
    fn default() -> Self {
        JobHeads::new()
    }
}

impl JobHeads {
    /// `MAX_JOBS` empty heads (allocates them all now: no write to a head ever allocates).
    pub fn new() -> JobHeads {
        let mut heads = Vec::with_capacity(MAX_JOBS);
        for _ in 0..MAX_JOBS {
            heads.push(JobHead::new());
        }
        JobHeads {
            heads,
            with_channel: AtomicUsize::new(0),
        }
    }

    fn head(&self, id: JobId) -> Option<&JobHead> {
        self.heads.get(id.index() as usize)
    }

    /// The job's object (`None`: it has none). Lock-free only under the reader rule (the module comment); a scan that keeps nothing alive reads it
    /// under the ledger lock.
    pub fn obj(&self, id: JobId) -> Option<ObjId> {
        let h = self.head(id)?;
        let i = h.obj_index.load(Ordering::Acquire);
        let index = i.checked_sub(1)?;
        ObjId::from_words([u64::from(index), h.obj_gen.load(Ordering::Acquire)])
    }

    /// Set or clear the job's object. Under the ledger lock (`Jobs::object_made`, `Jobs::object_gone`): the set before the object's first handle, the
    /// clear after its last holder.
    pub(crate) fn set_obj(&self, id: JobId, obj: Option<ObjId>) {
        let Some(h) = self.head(id) else { return };
        match obj {
            Some(o) => {
                let [index, gen] = o.to_words();
                h.obj_gen.store(gen, Ordering::Release);
                // (an object's slot index is a u32: `to_words` widened it; the +1 cannot overflow below the slot table's bound)
                let index = u32::try_from(index).unwrap_or(u32::MAX - 1);
                h.obj_index
                    .store(index.saturating_add(1), Ordering::Release);
            }
            None => h.obj_index.store(0, Ordering::Release),
        }
    }

    /// The job's parent (`None` for the root and a free slot). Lock-free by a holder of a use of the job's record or of a descendant's.
    pub fn parent(&self, id: JobId) -> Option<JobId> {
        let p = self.head(id)?.parent.load(Ordering::Acquire);
        p.checked_sub(1).map(JobId::from_index)
    }

    /// Set at `Jobs::create`, under the ledger lock, before the record is reachable.
    pub(crate) fn set_parent(&self, id: JobId, parent: Option<JobId>) {
        if let Some(h) = self.head(id) {
            h.parent.store(
                parent.map_or(0, |p| p.index().saturating_add(1)),
                Ordering::Release,
            );
        }
    }

    /// The job's processes and live child job objects.
    pub fn direct(&self, id: JobId) -> u64 {
        self.head(id)
            .map_or(0, |h| h.direct.load(Ordering::Acquire))
    }

    /// The head of a freed record made empty (`Jobs::release`, under the ledger lock). The object is gone by then (it held a use of the record), and so
    /// `direct` is 0.
    pub(crate) fn reset(&self, id: JobId) {
        if let Some(h) = self.head(id) {
            debug_assert_eq!(
                h.direct.load(Ordering::Acquire),
                0,
                "a freed job still counts processes or child objects"
            );
            debug_assert_eq!(
                h.obj_index.load(Ordering::Acquire),
                0,
                "a freed job still has its object"
            );
            debug_assert_eq!(
                h.exc_state.load(Ordering::Acquire) & EXC_CHANNEL,
                0,
                "a freed job still has an exception channel (its object held it)"
            );
            h.obj_index.store(0, Ordering::Release);
            h.parent.store(0, Ordering::Release);
            h.direct.store(0, Ordering::Release);
            h.exc_state.store(0, Ordering::Release);
        }
    }

    /// JBO2: does the job's object hold an exception channel end? With no lock (a hint for a reader that holds no `OBJ`: a spawn's count of the levels
    /// that cover its thread, a fault's skip of a level with none; the end itself is read under the object's `OBJ`).
    pub fn has_channel(&self, id: JobId) -> bool {
        self.head(id)
            .is_some_and(|h| h.exc_state.load(Ordering::Acquire) & EXC_CHANNEL != 0)
    }

    /// JBO2: does any job have an exception channel? (0: a fault and a spawn skip the walk of the job levels.)
    pub fn any_channel(&self) -> bool {
        self.with_channel.load(Ordering::Acquire) > 0
    }

    /// JBO2: how many jobs have an exception channel (no lock; the debug report's and the tests').
    pub fn channel_count(&self) -> usize {
        self.with_channel.load(Ordering::Acquire)
    }

    /// JBO2: the job's object took (`true`) or let go of (`false`) its exception channel end. Only under the job object's `OBJ`, in the take that
    /// changed `JobObj::exc` (or by the destroyer of the dead object, which owns it): so the writers of one head are serialised. The count is raised
    /// before the bit is set and lowered after it is cleared (never below the bits set).
    pub(crate) fn set_channel(&self, id: JobId, on: bool) {
        let Some(h) = self.head(id) else { return };
        let was = h.exc_state.load(Ordering::Acquire) & EXC_CHANNEL != 0;
        match (was, on) {
            (false, true) => {
                self.with_channel.fetch_add(1, Ordering::AcqRel);
                h.exc_state.fetch_or(EXC_CHANNEL, Ordering::AcqRel);
            }
            (true, false) => {
                h.exc_state.fetch_and(!EXC_CHANNEL, Ordering::AcqRel);
                self.with_channel.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }

    /// JBO2: the jobs whose head says they have an exception channel, lowest slot first, read with no lock (a scan's list of candidates: each is
    /// then looked at through its object, under the ledger lock and the object's `OBJ`). None at all when no job has one.
    pub fn with_channels(&self) -> impl Iterator<Item = JobId> + '_ {
        let n = if self.any_channel() {
            MAX_JOBS as u32
        } else {
            0
        };
        (0..n)
            .map(JobId::from_index)
            .filter(move |&id| self.has_channel(id))
    }

    /// JBO2: the first job at or after slot `from` whose head says it has an exception channel (the reap's fallback scan, a cursor: each step looks only
    /// at the slots after the last, so a whole scan is one pass over the heads). None when no job has one.
    pub fn next_with_channel(&self, from: u32) -> Option<JobId> {
        if !self.any_channel() {
            return None;
        }
        (from..MAX_JOBS as u32)
            .map(JobId::from_index)
            .find(|&id| self.has_channel(id))
    }

    /// The jobs whose object holds its structure reference (`direct > 0` and an object), lowest slot first: roots of a whole-graph sweep, which a
    /// structure reference is (the in-flight pass sees it as a reference from outside by itself). Read with no lock: a job whose `direct` rises after
    /// the read was made live by a creation through a handle, which the sweep's table walk or its insert barrier shaded. **The one exception to the
    /// reader rule:** it holds nothing, so a name may be stale or, if the head is cleared and set again between the two words' loads, mixed; its result
    /// may only be shaded (an extra mark, or an id the registry finds dead and skips), never retained, locked or acted on. A scan that acts on what it
    /// finds reads under the ledger's lock.
    pub fn held_objects(&self) -> impl Iterator<Item = ObjId> + '_ {
        (0..MAX_JOBS as u32).filter_map(move |i| {
            let id = JobId::from_index(i);
            if self.direct(id) > 0 {
                self.obj(id)
            } else {
                None
            }
        })
    }

    /// One more process or child job object in `id` (the 0 -> 1 step of the module comment), at the creation's admission, in the section that resolved
    /// the name the creation came through. First a compare-and-swap that succeeds when the count is already positive (the structure reference exists:
    /// no lock, no reference taken). Otherwise `retain` is asked for a counted reference to the job's object, **taken under the caller's `HT` with the
    /// handle looked up again** (or a reference the kernel holds for good): if the add then finds 0, that reference is the structure reference;
    /// otherwise a racing creation made one, and `release` gives this one back. False: `retain` answered [`Held::Gone`], and nothing is counted.
    pub fn up(
        &self,
        id: JobId,
        retain: &mut dyn FnMut() -> Held,
        release: &mut dyn FnMut(),
    ) -> bool {
        let Some(h) = self.head(id) else {
            return false;
        };
        // (1) the count is positive: the structure reference exists, and the count keeps it while this creation lives
        let mut d = h.direct.load(Ordering::Acquire);
        while d > 0 {
            match h.direct.compare_exchange_weak(
                d,
                d.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => d = now,
            }
        }
        #[cfg(not(feature = "fault-jobhead-unretained"))]
        {
            // (2) a reference first, then the add: a 1 -> 0 racing this one releases the old structure reference, never this one
            let held = retain();
            if held == Held::Gone {
                return false;
            }
            if h.direct.fetch_add(1, Ordering::AcqRel) != 0 && held == Held::Retained {
                release();
            }
            true
        }
        #[cfg(feature = "fault-jobhead-unretained")]
        {
            // (the negative control: a look at the count, then the add, and the reference taken only by a creation that looked first: two creations
            // that both saw 0 keep two references, and one that saw a count that fell to 0 before its add keeps none)
            let _ = &release;
            let first = h.direct.load(Ordering::Acquire) == 0;
            h.direct.fetch_add(1, Ordering::AcqRel);
            if first && retain() == Held::Gone {
                h.direct.fetch_sub(1, Ordering::AcqRel);
                return false;
            }
            true
        }
    }

    /// One process or child job object less in `id` (the 1 -> 0 step): true when the count reached 0, and the caller releases the structure reference
    /// (of [`JobHeads::obj`], alive until that release), through the registry's bounded release work. A count already at 0 is a caller's bug: it is
    /// left alone (debug-asserted).
    pub fn down(&self, id: JobId) -> bool {
        let Some(h) = self.head(id) else {
            return false;
        };
        let mut d = h.direct.load(Ordering::Acquire);
        loop {
            let Some(next) = d.checked_sub(1) else {
                debug_assert!(false, "a job's direct count went below 0");
                return false;
            };
            match h
                .direct
                .compare_exchange_weak(d, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return d == 1,
                Err(now) => d = now,
            }
        }
    }
}
