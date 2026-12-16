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
//! | `closed_link` (KLIM10) | by [`JobHeads::note_closed`] (0 to 1 by a compare-and-swap, then the next job's word, then the stack's head by a compare-and-swap) and by [`JobHeads::next_closed`] (back to 0, after the next job's word was read) | by the same, `Acquire` |
//! | `listed` (KLIM11) | under the job's own lock, in the take that makes a list of the job's (its memory-pressure objects, its pagers) not empty or empty: [`JobHeads::note_listed`] and [`JobHeads::note_unlisted`] | with no lock, `Acquire`, by [`JobHeads::seek_listed`] |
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
use crate::sync::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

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
    /// KLIM10: this job's place on the stack of jobs whose exception channel's user end closed ([`JobHeads::note_closed`]): 0 not on it (and not in a claimed list
    /// being walked), 1 on it and last, `n + 2` on it with job slot `n` next. Never reset with the head: a job that goes while queued stays queued for the reap
    /// to look at (it finds nothing, or what a new job in the slot has).
    closed_link: AtomicU32,
    /// KLIM11: bit 0, the job's list of memory-pressure objects is not empty; bit 1, its list of pagers is not (the index the walks of those lists go through,
    /// [`JobHeads::seek_listed`]). Written under the job's own lock, in the take that makes the list not empty or empty. A byte in the head's padding.
    listed: AtomicU8,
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

/// The two lists of a job the walks go through an index of (KLIM11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listed {
    /// The job's memory-pressure objects (`Jobs::pressure_next`).
    Pressure = 0,
    /// The job's pagers (`Jobs::pager_next`).
    Pagers = 1,
}

impl Listed {
    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

impl JobHead {
    /// The parent's slot (`None`: the root or a free slot), for the CPU accounting's climb (no lock).
    pub(crate) fn parent_slot(&self) -> Option<u32> {
        self.parent.load(Ordering::Acquire).checked_sub(1)
    }

    pub(crate) fn new() -> JobHead {
        JobHead {
            obj_index: AtomicU32::new(0),
            obj_gen: AtomicU64::new(0),
            parent: AtomicU32::new(0),
            direct: AtomicU64::new(0),
            exc_state: AtomicU64::new(0),
            closed_link: AtomicU32::new(0),
            listed: AtomicU8::new(0),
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
    /// KLIM11: the index over the `listed` bytes, per kind of list (the pressure objects' first, then the pagers'): for each chunk of [`crate::job::JOB_CHUNK`] slots the
    /// number of its jobs whose byte is set (`chunk_counts`, at most 64), and for each word of 64 chunks the sum of those (`word_counts`). **Exact counts, not bits:**
    /// a job adds one at its byte's 0 to 1 and takes one at its 1 to 0, both under its own lock, so there is no stale state to clear and no clear-and-look-again
    /// that a second walker could meet half done. A count is never below the number of bytes set whose lister has returned. Sized for the directory's capacity when
    /// the heads are made (a byte per 64 slots and a word per 4,096, for each kind), so a job costs nothing of its own.
    chunk_counts: alloc::boxed::Box<[AtomicU8]>,
    word_counts: alloc::boxed::Box<[AtomicU32]>,
    chunks: usize,
    words: usize,
    /// KLIM12: how many job slots (heads, index words, chunk counts) walks have looked at since the heads were made: a diagnostic, added to once a step (never a
    /// per-slot write), that the host tests read to show a call does not walk the table ([`JobHeads::slot_looks`]).
    looks: AtomicU64,
    /// KLIM10: the first job on the stack of closed exception channels (its slot plus one; 0: none), linked through `JobHead::closed_link`.
    closed: AtomicU32,
    /// (the negative control `fault-closed-clear-late`: the job whose link is cleared at the next take)
    #[cfg(feature = "fault-closed-clear-late")]
    late: AtomicU32,
}

#[cfg(feature = "std-cells")]
impl Default for JobHeads {
    fn default() -> Self {
        JobHeads::new()
    }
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
        let chunks = (dir.capacity() as usize).div_ceil(crate::job::JOB_CHUNK as usize);
        let words = chunks.div_ceil(64);
        JobHeads {
            chunk_counts: (0..chunks.saturating_mul(2))
                .map(|_| AtomicU8::new(0))
                .collect(),
            word_counts: (0..words.saturating_mul(2))
                .map(|_| AtomicU32::new(0))
                .collect(),
            chunks,
            words,
            dir,
            with_channel: AtomicUsize::new(0),
            installing: AtomicUsize::new(0),
            kills: AtomicU64::new(0),
            looks: AtomicU64::new(0),
            closed: AtomicU32::new(0),
            #[cfg(feature = "fault-closed-clear-late")]
            late: AtomicU32::new(0),
        }
    }

    /// KLIM12: how many job slots walks have looked at, in all (see `looks`): the whole-table forms add the table, a sliced walk its step, the index of
    /// KLIM11 each look at one of its words, counts or chunks, and the host's directory every lookup of a slot. A call that does not walk the table leaves it where it was.
    pub fn slot_looks(&self) -> u64 {
        self.looks
            .load(Ordering::Relaxed)
            .saturating_add(self.dir.lookups())
    }

    /// (a host test's diagnostic: the kernel's build does not write it)
    pub(crate) fn note_looks(&self, n: usize) {
        if cfg!(feature = "std-cells") {
            self.looks.fetch_add(n as u64, Ordering::Relaxed);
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
            debug_assert_eq!(
                h.listed.load(Ordering::Acquire),
                0,
                "a freed job still lists pressure objects or pagers"
            );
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
    /// **The whole table in one step** (to the high-water mark): for the audits and the tests, never the reap (KLIM10: the reap takes the jobs
    /// whose channel closed off [`JobHeads::next_closed`]'s list, so it costs the closes, not the jobs).
    pub fn with_channels_whole_table(&self) -> impl Iterator<Item = JobId> + '_ {
        let n = if self.any_channel() {
            self.dir.published()
        } else {
            0
        };
        self.note_looks(n as usize);
        (0..n)
            .map(JobId::from_index)
            .filter(move |&id| self.has_channel(id))
    }

    /// KLIM10: the user end of job `id`'s exception channel closed (the registry's watch, `Dying::peer_told`, after the kernel end's word was stored): put the
    /// job on the stack the reap takes from, unless it is on it already (or in a list a reaper claimed and has not reached: that reaper looks at the job after
    /// this close, see below). No allocation, no lock, no wait: the node is the job's own head.
    ///
    /// **Ordering.** The 0 to 1 step of `closed_link` is an acquire-release compare-and-swap: it takes the head's link from a reaper's release store of 0
    /// (so the reaper's read of the link's old next word is over before the word is written again). The next word is stored, then the stack's head swung
    /// to this job by a release compare-and-swap, so a reaper's acquire swap of the head sees the word (and, through the chain of read-modify-writes, the
    /// words of every job below). **No close is lost:** a push refused because the job is queued is a close the reaper that claims it still sees: that
    /// reaper stores 0 in the link *before* it looks at the job's channel, and the look takes the end's lock, which the close's take (before this call)
    /// released: either the look comes after the close (and sees it), or the close's take is after the look's, which is after the 0, and then this
    /// compare-and-swap, after the close's take, sees the 0 and pushes.
    /// The look reads the job's object and its end under their locks and not the head's hint bit (a store then a load with nothing to order them). One close the
    /// entry cannot cover: the user end closed while its install was between the begin and the commit (the end is not the job's yet); the commit looks at the
    /// end itself after it stores it (`ksys::exception::install_commit`).
    pub fn note_closed(&self, id: JobId) -> bool {
        let Some(h) = self.head(id) else { return false };
        if h.closed_link
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return true;
        }
        let me = id.index().saturating_add(1);
        let mut top = self.closed.load(Ordering::Relaxed);
        loop {
            // (the word is the stack's head plus one past the nil: 1 is the bottom, `n + 2` the job of slot `n` below)
            h.closed_link
                .store(top.saturating_add(1), Ordering::Relaxed);
            let order = if cfg!(feature = "fault-closed-relaxed") {
                Ordering::Relaxed
            } else {
                Ordering::Release
            };
            match self
                .closed
                .compare_exchange_weak(top, me, order, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => top = now,
            }
        }
    }

    /// KLIM10: are there jobs on the stack of closed channels? One load (the reap's look before it claims).
    pub fn closed_pending(&self) -> bool {
        self.closed.load(Ordering::Acquire) != 0
    }

    /// KLIM10: take every job off the stack of closed channels at once (one swap: the list is the caller's alone, however many reapers there are, and no
    /// pop can meet a head that was pushed again, so there is no ABA). The cursor [`JobHeads::next_closed`] walks; 0 for an empty stack.
    pub fn claim_closed(&self) -> u32 {
        self.closed.swap(0, Ordering::Acquire)
    }

    /// KLIM10: the next job of a claimed list, the cursor moved on (0 at the end). The job's link is read first and then set to 0, so a close after it
    /// pushes the job again, and the caller looks at the job's channel **after** this call: a close that was refused while the job was in the list is seen
    /// by that look (see [`JobHeads::note_closed`]). A job can have gone, and its slot be another's: the caller reads everything it acts on through
    /// the job's object (a stale entry is a look at nothing).
    pub fn next_closed(&self, cursor: &mut u32) -> Option<JobId> {
        #[cfg(feature = "fault-closed-clear-late")]
        if *cursor == 0 {
            let before = self.late.swap(0, Ordering::AcqRel);
            if let Some(p) = before
                .checked_sub(1)
                .and_then(|i| self.head(JobId::from_index(i)))
            {
                p.closed_link.store(0, Ordering::Release);
            }
        }
        let me = cursor.checked_sub(1)?;
        let id = JobId::from_index(me);
        let Some(h) = self.head(id) else {
            // (a slot that is not made cannot have been pushed: a stale or invented cursor ends the walk)
            *cursor = 0;
            return None;
        };
        let link = h.closed_link.load(Ordering::Acquire);
        debug_assert!(link >= 1, "a job in a claimed list has its link set");
        *cursor = link.saturating_sub(1);
        #[cfg(not(feature = "fault-closed-clear-late"))]
        h.closed_link.store(0, Ordering::Release);
        #[cfg(feature = "fault-closed-clear-late")]
        {
            // (the negative control: the link is cleared when the next job is taken, so after the caller's look at this one: a close that is refused
            // meanwhile is a close nobody looks at)
            let before = self.late.swap(me.saturating_add(1), Ordering::AcqRel);
            if let Some(p) = before
                .checked_sub(1)
                .and_then(|i| self.head(JobId::from_index(i)))
            {
                p.closed_link.store(0, Ordering::Release);
            }
        }
        Some(id)
    }

    /// The counts of chunk `chunk` for `kind`: its own and its word's.
    fn counts_of(&self, kind: Listed, chunk: u32) -> Option<(&AtomicU8, &AtomicU32)> {
        let c = chunk as usize;
        if c >= self.chunks {
            return None;
        }
        let at = (kind as usize).checked_mul(self.chunks)?.checked_add(c)?;
        let w = (kind as usize)
            .checked_mul(self.words)?
            .checked_add(c / 64)?;
        Some((self.chunk_counts.get(at)?, self.word_counts.get(w)?))
    }

    /// KLIM11: the job's list of `kind` is not empty now. **Under the job's own lock, after the insert** (so the writers of one head are serialised, and a walker
    /// that locks the job finds the entry): the head's byte, then the chunk's count and its word's. A job already listed does nothing.
    pub(crate) fn note_listed(&self, id: JobId, kind: Listed) {
        let Some(h) = self.head(id) else { return };
        if h.listed.load(Ordering::Relaxed) & kind.bit() != 0 {
            return;
        }
        h.listed.fetch_or(kind.bit(), Ordering::Release);
        if let Some((c, w)) = self.counts_of(kind, id.index() / crate::job::JOB_CHUNK) {
            c.fetch_add(1, Ordering::AcqRel);
            w.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// KLIM11: the job's list of `kind` is empty now. **Under the job's own lock, after the removal that emptied it**: the byte goes, then the counts come down.
    pub(crate) fn note_unlisted(&self, id: JobId, kind: Listed) {
        if cfg!(feature = "fault-listed-stays") {
            return;
        }
        let Some(h) = self.head(id) else { return };
        if h.listed.fetch_and(!kind.bit(), Ordering::AcqRel) & kind.bit() == 0 {
            return;
        }
        if let Some((c, w)) = self.counts_of(kind, id.index() / crate::job::JOB_CHUNK) {
            c.fetch_sub(1, Ordering::AcqRel);
            w.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// KLIM11: the first slot of chunk `chunk`, from `from` in it, whose job's list of `kind` is not empty.
    fn first_listed(&self, kind: Listed, chunk: u32, from: u32) -> Option<u32> {
        (from..crate::job::JOB_CHUNK).find(|&k| {
            let slot = chunk
                .saturating_mul(crate::job::JOB_CHUNK)
                .saturating_add(k);
            self.head(JobId::from_index(slot))
                .is_some_and(|h| h.listed.load(Ordering::Acquire) & kind.bit() != 0)
        })
    }

    /// KLIM11: move `*at` to the first slot at or after it whose job's list of `kind` is not empty, by the counts: a word with a count of 0 is skipped (4,096
    /// slots at a look), a chunk with a count of 0 is not read, and a chunk with a count is read (`JOB_CHUNK` bytes). True with `*at` on that slot. False with
    /// `*at` where the next call goes on: the budget is spent (it counts a look at a word of the index, at its chunks' counts and at a chunk's bytes), or the slots are
    /// over (`*at` at or past the high-water mark: the caller says the walk ended).
    ///
    /// **What bounds the work**, for a whole pass: `published / 4096` word counts, the 64 chunk counts under each word that has a listed job, and `JOB_CHUNK` bytes
    /// for each chunk that has one: it follows the jobs that hold entries (at most `64 + 64 x 64` loads for a job, shared with the others in its chunk and word),
    /// not the jobs. No clearing, no second look: a walk writes nothing, so any number of walks may run at once and none can hide a job from another. A job
    /// listed while the pass runs is seen or not; one listed before the pass began (its lister returned and told the walker, as every caller does through
    /// the registry) is seen.
    pub(crate) fn seek_listed(&self, kind: Listed, at: &mut u32, budget: &mut usize) -> bool {
        let start = *budget;
        let found = self.seek_listed_in(kind, at, budget);
        self.note_looks(start.saturating_sub(*budget));
        found
    }

    fn seek_listed_in(&self, kind: Listed, at: &mut u32, budget: &mut usize) -> bool {
        loop {
            if *budget == 0 || *at >= self.dir.published() {
                return false;
            }
            let chunk = *at / crate::job::JOB_CHUNK;
            let word = chunk / 64;
            let word_end = word.saturating_add(1).saturating_mul(64);
            *budget = budget.saturating_sub(1);
            let held = self
                .counts_of(kind, chunk)
                .is_some_and(|(_, w)| w.load(Ordering::Acquire) != 0);
            let next = if held {
                (chunk..word_end).find(|&c| {
                    self.counts_of(kind, c)
                        .is_some_and(|(n, _)| n.load(Ordering::Acquire) != 0)
                })
            } else {
                None
            };
            let Some(c) = next else {
                *at = word_end.saturating_mul(crate::job::JOB_CHUNK);
                continue;
            };
            if c != chunk {
                *at = c.saturating_mul(crate::job::JOB_CHUNK);
            }
            if *budget == 0 {
                return false;
            }
            *budget = budget.saturating_sub(1);
            let from = *at % crate::job::JOB_CHUNK;
            if let Some(k) = self.first_listed(kind, c, from) {
                *at = c.saturating_mul(crate::job::JOB_CHUNK).saturating_add(k);
                return true;
            }
            *at = c.saturating_add(1).saturating_mul(crate::job::JOB_CHUNK);
        }
    }

    /// The jobs whose object holds its structure reference (`direct > 0` and an object), lowest slot first: roots of a whole-graph sweep, which a
    /// structure reference is (the in-flight pass sees it as a reference from outside by itself). Read with no lock: a job whose `direct` rises after
    /// the read was made live by a creation through a handle, which the sweep's table walk or its insert barrier shaded. **The one exception to the
    /// reader rule:** it holds nothing, so a name may be stale or, if the head is cleared and set again between the two words' loads, mixed; its result
    /// may only be shaded (an extra mark, or an id the registry finds dead and skips), never retained, locked or acted on. A scan that acts on what it
    /// finds reads under the job's own lock. **The whole table in one step**: for the audits and the tests; the sweep's roots use
    /// [`JobHeads::held_objects_step`].
    pub fn held_objects_whole_table(&self) -> impl Iterator<Item = ObjId> + '_ {
        self.note_looks(self.dir.published() as usize);
        (0..self.dir.published()).filter_map(move |i| {
            let id = JobId::from_index(i);
            if self.direct(id) > 0 {
                self.obj(id)
            } else {
                None
            }
        })
    }

    /// One step of the walk [`JobHeads::held_objects_whole_table`] makes (KLIM1: the sweep's roots, `budget` heads a slice): the objects of the heads from `*cursor` on, no
    /// more than `budget` heads looked at, are given to `f` (under `held_objects_whole_table`' reading rule), and the cursor moves past them. True while heads remain.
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
        self.note_looks(n);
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

    /// KLIM10: the stack of closed channels queues a job once, hands every job over once, and queues it again after it was handed over.
    #[test]
    fn the_closed_stack_queues_once_and_hands_over_each_job_once() {
        let heads = JobHeads::with_slots(16);
        let (a, b, c) = (
            JobId::from_index(3),
            JobId::from_index(7),
            JobId::from_index(1),
        );
        assert!(!heads.closed_pending());
        assert_eq!(heads.claim_closed(), 0, "an empty stack claims nothing");
        for j in [a, b, a, c, b] {
            assert!(heads.note_closed(j));
        }
        assert!(heads.closed_pending());
        let mut cursor = heads.claim_closed();
        assert!(!heads.closed_pending(), "the claim took the whole stack");
        let mut seen = alloc::vec::Vec::new();
        while let Some(j) = heads.next_closed(&mut cursor) {
            if seen.is_empty() {
                // (a close while the list is walked: the job it names is not in the walk's rest, so it is queued again)
                assert!(heads.note_closed(j));
            }
            seen.push(j.index());
        }
        assert_eq!(seen, alloc::vec![1, 7, 3], "last in, first out, each once");
        assert_eq!(cursor, 0);
        assert!(
            heads.closed_pending(),
            "the job closed during the walk is queued"
        );
        let mut cursor = heads.claim_closed();
        assert_eq!(heads.next_closed(&mut cursor).map(JobId::index), Some(1));
        assert_eq!(heads.next_closed(&mut cursor), None);
    }

    /// KLIM10: 10,000 closes are 10,000 hand-overs and no more, whatever the table's size; and the head costs no more than it did (the link fits the
    /// padding a head had).
    #[test]
    fn the_closed_stack_costs_the_closes() {
        let jobs = crate::job::Jobs::new();
        let ids: alloc::vec::Vec<JobId> = (0..10_000)
            .map(|_| {
                jobs.create(JobId::ROOT, crate::job::Limits::UNLIMITED)
                    .unwrap()
            })
            .collect();
        let heads = jobs.heads();
        for &id in &ids {
            assert!(heads.note_closed(id));
        }
        let mut cursor = heads.claim_closed();
        let mut n = 0;
        while heads.next_closed(&mut cursor).is_some() {
            n += 1;
        }
        assert_eq!(n, 10_000);
        assert!(
            core::mem::size_of::<JobHead>() <= 56,
            "a head is {} bytes",
            core::mem::size_of::<JobHead>()
        );
    }
}
