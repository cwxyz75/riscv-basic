//! The job heads (JBO1, OD336 (3)): one head per job slot of the ledger (`JobSlot::head`, by `JobId::index`: KLIM1, the heads live in the job directory's
//! slots beside the ledger's records), made with them and kept outside the ledger and outside any lock. A head holds what a holder of a job reads with no lock: the job's one object, its parent, and `direct`, the count that keeps the
//! object alive while the job has processes or live child job objects (Zircon's rule: the object is the job).
//!
//! | Field | Written | Read |
//! |---|---|---|
//! | `obj` | set when the job's object is made, cleared at its destruction, both under the job's own lock (`JOB`, LGS3: `Jobs::object_made`, `Jobs::object_gone`) | with no lock by a holder that keeps the object alive; under the job's lock by a scan that holds nothing |
//! | `parent` | `Jobs::create`, before the record is reachable | with no lock by any holder of a use of the record or of a descendant's |
//! | `direct` | [`JobHeads::up`] and [`JobHeads::down`] | with no lock |
//! | `exc_state` (JBO2) | under the job object's `OBJ`, in the take that changes its exception channel end (`ipc::JobObj::exc`), or by the object's destroyer, which owns the dead body | with no lock |
//! | `np_shown` (LGS3) | under the job object's `OBJ`, in the take that sets the object's NO_PROCESSES to the same value (`ipc::sync_job_signals`), `SeqCst` | with no lock, `SeqCst` |
//!
//! A head is reset when its record is freed (`Jobs::release`, by the holder of its last use). **The reader rule:** a lock-free reader of `obj` holds the object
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
//! at all. Bits 2 to 63 are the number of a channel install under way (OLF4, P25; 0 none), which a spawn counts as a channel, and bit 1 says that
//! install is being undone (a spawn no longer counts it; no second one starts yet). [`JobHeads::with_channel`] counts the jobs with bit 0 set (the fault path's "no job has a
//! channel" test): it is raised before a bit is set and lowered after one is cleared, so it is never below the number of bits set.

use crate::job::{JobDir, JobId};
use crate::object::ObjId;
use crate::sync::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// One job's head (see the module comment).
pub(crate) struct JobHead {
    /// The object's slot index plus one (0: the job has no object).
    obj_index: AtomicU32,
    /// The object's generation (meaningful only while `obj_index` is not 0: generation 0 is a valid generation).
    obj_gen: AtomicU64,
    /// The parent's index plus one (0: none, the root, or a free slot).
    parent: AtomicU32,
    /// The job's own processes (from their admission to the end of their teardown) and its live child job objects.
    direct: AtomicU64,
    /// JBO2: bit 0, the job's object holds an exception channel end (`EXC_CHANNEL`); bit 1 and bits 2 to 63, an install under way (OLF4).
    exc_state: AtomicU64,
    /// LGS3: the value of NO_PROCESSES the job's object shows (true at creation: a new job has no process), stored in the take of the object's `OBJ`
    /// that sets the signal, so `ipc::sync_job_signals` skips a level whose flag would not change with no lock at all.
    np_shown: AtomicBool,
    /// OLF1: the number ([`JobHeads::kills`]) of the last `job_kill` of this job, and its exit code (the low 32 bits). A creation that overlapped the
    /// kill reads them after its process is in the job's members, which the kill's walk reads under the same job's lock.
    killed_at: AtomicU64,
    kill_code: AtomicU64,
}

/// `exc_state`'s bit 0: the job's object holds the kernel's end of an exception channel.
const EXC_CHANNEL: u64 = 1;
/// Bit 1: the install under way is being undone.
const EXC_UNDOING: u64 = 2;
/// The install's number starts at this bit.
const EXC_SERIAL: u32 = 2;

impl JobHead {
    pub(crate) fn new() -> JobHead {
        JobHead {
            obj_index: AtomicU32::new(0),
            obj_gen: AtomicU64::new(0),
            parent: AtomicU32::new(0),
            direct: AtomicU64::new(0),
            exc_state: AtomicU64::new(0),
            np_shown: AtomicBool::new(true),
            killed_at: AtomicU64::new(0),
            kill_code: AtomicU64::new(0),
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

/// The table of heads, one per ledger slot (a view of the job directory's slots, KLIM1).
pub struct JobHeads {
    dir: alloc::sync::Arc<dyn JobDir>,
    /// JBO2: how many jobs have `exc_state` bit 0 set (never fewer: see the module comment).
    with_channel: AtomicUsize,
    /// OLF4: how many jobs have an install under way that spawns count (never fewer).
    installing: AtomicUsize,
    /// OLF1: how many `job_kill`s there have been.
    kills: AtomicU64,
}

#[cfg(feature = "std-cells")]
impl Default for JobHeads {
    fn default() -> Self {
        JobHeads::new()
    }
}

/// What a step of [`JobHeads::next_with_channel`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelStep {
    /// The first job with a channel at or after the cursor.
    Found(JobId),
    /// The budget ran out first: go on from this slot.
    More(u32),
    /// No job at or after the cursor has one.
    End,
}

impl JobHeads {
    /// Heads of their own over a host directory of the default capacity (the tests that need no ledger).
    #[cfg(feature = "std-cells")]
    pub fn new() -> JobHeads {
        JobHeads::with_slots(crate::job::HostJobDir::DEFAULT_CAPACITY)
    }

    /// Heads of their own over a host directory of at most `slots` jobs (the model checkers' small worlds).
    #[cfg(feature = "std-cells")]
    pub fn with_slots(slots: u32) -> JobHeads {
        JobHeads::on(alloc::sync::Arc::new(
            crate::job::HostJobDir::with_capacity(slots),
        ))
    }

    /// The heads of the slots of `dir` (the ledger's own, and the kernel's).
    pub fn on(dir: alloc::sync::Arc<dyn JobDir>) -> JobHeads {
        JobHeads {
            dir,
            with_channel: AtomicUsize::new(0),
            installing: AtomicUsize::new(0),
            kills: AtomicU64::new(0),
        }
    }

    fn head(&self, id: JobId) -> Option<&JobHead> {
        self.dir.slot(id.index()).map(crate::job::JobSlot::head)
    }

    /// The job's object (`None`: it has none). Lock-free only under the reader rule (the module comment); a scan that keeps nothing alive reads it
    /// under the job's own lock.
    pub fn obj(&self, id: JobId) -> Option<ObjId> {
        let h = self.head(id)?;
        let i = h.obj_index.load(Ordering::Acquire);
        let index = i.checked_sub(1)?;
        ObjId::from_words([u64::from(index), h.obj_gen.load(Ordering::Acquire)])
    }

    /// How many `job_kill`s have marked a job so far: what a creation reads **before** it is charged ([`JobHeads::killed_since`]).
    pub fn kills(&self) -> u64 {
        self.kills.load(Ordering::SeqCst)
    }

    /// `job_kill` of `id` with `code`: after the job's limits went to 0, before its walk looks at any member. Kills may be made at once (OLF4): each takes its own
    /// number, and the mark of a job keeps the later one.
    pub fn note_kill(&self, id: JobId, code: i32) {
        let n = self.kills.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if let Some(h) = self.head(id) {
            h.kill_code.store(u64::from(code as u32), Ordering::SeqCst);
            h.killed_at.fetch_max(n, Ordering::SeqCst);
        }
    }

    /// The code of a `job_kill` of `id` or an ancestor made after `kills` was read (the nearest job's), if any. A creation asks once its process is a
    /// member: a kill whose walk missed the process marked before it looked, so the mark is seen here.
    pub fn killed_since(&self, id: JobId, kills: u64) -> Option<i32> {
        let mut j = Some(id);
        while let Some(x) = j {
            let h = self.head(x)?;
            if h.killed_at.load(Ordering::SeqCst) > kills {
                return Some(h.kill_code.load(Ordering::SeqCst) as u32 as i32);
            }
            j = self.parent(x);
        }
        None
    }

    /// Set or clear the job's object. Under the job's own lock (LGS3) (`Jobs::object_made`, `Jobs::object_gone`): the set before the object's first handle, the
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

    /// Set at `Jobs::create`, before the record is reachable.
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

    /// The head of a freed record made empty (`Jobs::release`, by the holder of its last use, LGS3). The object is gone by then (it held a use of the record), and so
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
            // (an install still under way on a job that goes: it is counted no more, and its own end finds another number or none)
            if h.exc_state.swap(0, Ordering::AcqRel) >> EXC_SERIAL != 0 {
                self.installing.fetch_sub(1, Ordering::AcqRel);
            }
            h.np_shown.store(true, Ordering::SeqCst);
            h.killed_at.store(0, Ordering::SeqCst);
        }
    }

    /// LGS3: the NO_PROCESSES value the job's object shows (`np_shown`), read with no lock (`SeqCst`: the load of the store-load pair of
    /// `ipc::sync_job_signals`).
    pub fn np_shown(&self, id: JobId) -> bool {
        self.head(id)
            .is_none_or(|h| h.np_shown.load(Ordering::SeqCst))
    }

    /// LGS3: the job's object now shows NO_PROCESSES as `v`: in the take of the object's `OBJ` that set the signal (`ipc::sync_job_signals`), so
    /// the head's writers are serialised by that lock; and once by `ipc::job_object_body` as the object is made, before `object_made` (no other
    /// writer can run then: `sync_job_signals` stores only for a job with an object), followed by a sync of the level. `SeqCst`: the store of the store-load pair (the setter reads the counter again after it).
    pub(crate) fn set_np_shown(&self, id: JobId, v: bool) {
        if let Some(h) = self.head(id) {
            h.np_shown.store(v, Ordering::SeqCst);
        }
    }

    /// LGS3: bring job `id`'s NO_PROCESSES up to date with its process count, a level of `ipc::sync_job_signals` (and of the loom model
    /// `no_processes_concurrency`). `count` reads the job's process count (the ledger's counter: the job and everything below it, never stocked,
    /// `SeqCst`). `show` takes the job's object's `OBJ` and, under it, calls the closure it is given (which reads the count again, stores the
    /// value in `np_shown` and returns it) and sets the object's flag to what it returned; `show` returns false when the job has no object (nothing
    /// to show).
    ///
    /// With no lock while the head already shows the count's value: a process's create or end that does not change the signal takes no `OBJ` of
    /// its job (the common case: a job that keeps a process). When it differs, the set is made under the object's `OBJ`, and the count is read
    /// again after the lock is let go: a change of the count between the set's read and the head's store (whose own sync saw the head not yet
    /// stored and skipped) is seen here, and the level done again. Store-load pairs, both `SeqCst`: the changer's count store then head load,
    /// this setter's head store then count load; one of the two sees the other.
    pub fn sync_np(
        &self,
        id: JobId,
        count: &dyn Fn() -> u64,
        show: &mut dyn FnMut(&mut dyn FnMut() -> bool) -> bool,
    ) {
        loop {
            let want = count() == 0;
            if self.np_shown(id) == want {
                return;
            }
            let mut set = want;
            let had = show(&mut || {
                let now = count() == 0;
                self.set_np_shown(id, now);
                set = now;
                now
            });
            if !had || cfg!(feature = "fault-np-no-reread") {
                return;
            }
            if (count() == 0) == set {
                return;
            }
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

    /// OLF4: does job `id` cover the threads below it: it has a channel, or one is being installed? With no lock (a spawn's count of levels).
    pub fn covers(&self, id: JobId) -> bool {
        self.head(id).is_some_and(|h| {
            let w = h.exc_state.load(Ordering::Acquire);
            w & EXC_CHANNEL != 0 || (w >> EXC_SERIAL != 0 && w & EXC_UNDOING == 0)
        })
    }

    /// OLF4: does any job cover anything ([`JobHeads::covers`])?
    pub fn any_cover(&self) -> bool {
        self.any_channel() || self.installing.load(Ordering::Acquire) > 0
    }

    /// OLF4: mark install number `serial` under way on `id`. Only under the job object's `OBJ`. False when one is already.
    pub(crate) fn begin_install(&self, id: JobId, serial: u64) -> bool {
        let Some(h) = self.head(id) else {
            return false;
        };
        if h.exc_state.load(Ordering::Acquire) >> EXC_SERIAL != 0 {
            return false;
        }
        self.installing.fetch_add(1, Ordering::AcqRel);
        h.exc_state.fetch_or(serial << EXC_SERIAL, Ordering::AcqRel);
        true
    }

    /// Change install number `serial`'s word on `id` by `f`, and only that install's: false when the head carries another number or none.
    fn update_install(&self, id: JobId, serial: u64, f: impl Fn(u64) -> u64) -> bool {
        let Some(h) = self.head(id) else {
            return false;
        };
        let mut w = h.exc_state.load(Ordering::Acquire);
        while w >> EXC_SERIAL == serial {
            match h
                .exc_state
                .compare_exchange(w, f(w), Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => w = now,
            }
        }
        false
    }

    /// OLF4: install number `serial` on `id` is being undone (spawns stop counting it).
    pub(crate) fn refuse_install(&self, id: JobId, serial: u64) {
        let _ = self.update_install(id, serial, |w| w | EXC_UNDOING);
    }

    /// OLF4: install number `serial` on `id` is over.
    pub(crate) fn end_install(&self, id: JobId, serial: u64) {
        if self.update_install(id, serial, |w| w & EXC_CHANNEL) {
            self.installing.fetch_sub(1, Ordering::AcqRel);
        }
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
    /// then looked at through its object, under the job's own lock and the object's `OBJ`, one after the other). None at all when no job has one.
    /// **The whole table in one step** (to the high-water mark): for the audits and the tests; a caller in a call or the fault path uses
    /// [`JobHeads::next_with_channel`].
    pub fn with_channels(&self) -> impl Iterator<Item = JobId> + '_ {
        let n = if self.any_channel() {
            self.dir.published()
        } else {
            0
        };
        (0..n)
            .map(JobId::from_index)
            .filter(move |&id| self.has_channel(id))
    }

    /// JBO2: the first job at or after slot `from` whose head says it has an exception channel, looking at no more than `budget` slots (KLIM1, KW1; the
    /// reap's fallback scan, a cursor: each step looks only at the slots after the last, so a whole scan is one pass over the heads). `End` when no job has
    /// one or none is left; `More(next)` when the budget ran out first.
    pub fn next_with_channel(&self, from: u32, budget: usize) -> ChannelStep {
        if !self.any_channel() {
            return ChannelStep::End;
        }
        let end = self.dir.published();
        let stop = u32::try_from(budget)
            .map_or(end, |b| from.saturating_add(b))
            .min(end);
        match (from..stop)
            .map(JobId::from_index)
            .find(|&id| self.has_channel(id))
        {
            Some(id) => ChannelStep::Found(id),
            None if stop >= end => ChannelStep::End,
            None => ChannelStep::More(stop),
        }
    }

    /// The jobs whose object holds its structure reference (`direct > 0` and an object), lowest slot first: roots of a whole-graph sweep, which a
    /// structure reference is (the in-flight pass sees it as a reference from outside by itself). Read with no lock: a job whose `direct` rises after
    /// the read was made live by a creation through a handle, which the sweep's table walk or its insert barrier shaded. **The one exception to the
    /// reader rule:** it holds nothing, so a name may be stale or, if the head is cleared and set again between the two words' loads, mixed; its result
    /// may only be shaded (an extra mark, or an id the registry finds dead and skips), never retained, locked or acted on. A scan that acts on what it
    /// finds reads under the job's own lock. **The whole table in one step**: for the audits and the tests; the sweep's roots use
    /// [`JobHeads::held_objects_step`].
    pub fn held_objects(&self) -> impl Iterator<Item = ObjId> + '_ {
        (0..self.dir.published()).filter_map(move |i| {
            let id = JobId::from_index(i);
            if self.direct(id) > 0 {
                self.obj(id)
            } else {
                None
            }
        })
    }

    /// One step of the walk [`JobHeads::held_objects`] makes (KLIM1: the sweep's roots, `budget` heads a slice): the objects of the heads from `*cursor` on, no
    /// more than `budget` heads looked at, are given to `f` (under `held_objects`' reading rule), and the cursor moves past them. True while heads remain.
    pub fn held_objects_step(
        &self,
        cursor: &mut u32,
        budget: usize,
        mut f: impl FnMut(ObjId),
    ) -> bool {
        let mut n = 0usize;
        while n < budget && *cursor < self.dir.published() {
            let id = JobId::from_index(*cursor);
            *cursor = cursor.saturating_add(1);
            n = n.saturating_add(1);
            if self.direct(id) > 0 {
                if let Some(o) = self.obj(id) {
                    f(o);
                }
            }
        }
        *cursor < self.dir.published()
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

#[cfg(test)]
mod tests {
    use super::*;

    /// OLF4: a job that goes while an install is under way on it is counted no more, and that install's late end touches nothing of the next
    /// job's in its slot.
    #[test]
    fn an_install_on_a_job_that_goes_is_counted_no_more() {
        let heads = JobHeads::with_slots(4);
        let id = JobId::from_index(2);
        assert!(heads.begin_install(id, 1));
        heads.reset(id);
        assert!(!heads.any_cover());
        assert!(heads.begin_install(id, 2));
        heads.refuse_install(id, 1);
        heads.end_install(id, 1);
        assert!(heads.covers(id), "the later install stands");
        heads.end_install(id, 2);
        assert!(!heads.covers(id));
        assert!(!heads.any_cover());
    }
}
