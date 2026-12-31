//! The user part of a thread's record (TTB3, OD335): what the syscall layer keeps about one user thread, **in the thread's own record** in the kernel's thread
//! table (`ThreadRec`), not in a map of the user state on the full path. The syscall layer is host-testable and takes `&mut UserState`, so it reaches the parts
//! through a [`PartDir`]: the kernel's finds the record by the epoch lookup of the thread table; the host tests' is a map of their own.
//!
//! One lock per thread, class [`Class::Thread`] (the thread id is the instance), guards the fields that more than one thread touches; the rest are atomics.
//! The lock is never taken twice at once, and the code that holds it takes only what the lock order allows after it (the thread object's `OBJ`, the job
//! ledger, `RQ`, `HEAP`): nothing here calls out to a hook that takes an earlier class (`HT`, the collector, the full path's sections are entered **before** it).
//!
//! Three lock-free flags are read by the thread itself on its way to user mode and into its waits, each written with `Release` by whoever changes the
//! field it mirrors, under the lock: `stop_owed` (`suspend.is_some()`), `regs_owed` (`pending_regs.is_some()`), and `interrupt` (the pending `thread_interrupt`,
//! an atomic of its own: stored, then the thread is woken by id; the sleeper prepared its park before it looked, PK1). They replace the three global
//! counts and their mirrors.

use abi::status::Status;
use core::ops::{Deref, DerefMut};
use kcore::fbox::FBox;
use kcore::sched::Tid;
use kcore::sync::{AtomicBool, AtomicU8, Ordering};
use klock::aslock::HookMachine;
use klock::{Class, Guard, Spin};

/// What `thread_write_state` leaves for a parked thread to apply to its own frame when it wakes.
#[derive(Default)]
pub struct PendingRegs {
    /// A new GENERAL image, in the box of the thread's starting image (`UThread::regs_spare`).
    pub general: Option<FBox<[u64; 32]>>,
    /// FP state was written: the frame's FS says Initial so the return loads it.
    pub fp: bool,
    /// Vector state was written.
    pub vec: bool,
}

/// The fields of a user thread that are guarded by its `THREAD` lock. `suspend` and `pending_regs` are private: they change only through [`Locked`], which
/// keeps `stop_owed` and `regs_owed` equal to "there is one".
#[derive(Default)]
pub struct UThread {
    /// The thread's object (none for a detached thread), to mark it TERMINATED when it ends.
    pub obj: Option<kcore::object::ObjId>,
    suspend: Option<kcore::suspend::Suspend>,
    /// The GENERAL register image (`abi::thread_state`) of a thread that has not entered user mode yet (EX1): `thread_read_state` and
    /// `thread_write_state` act on it, and the thread starts from it. Made by the spawner.
    pub initial_regs: Option<FBox<[u64; 32]>>,
    /// Register writes for a thread parked at the return to user mode, applied by the thread itself to its own frame when it wakes (EX1).
    /// (WN8: nothing is allocated for it, so `thread_write_state` is never refused for memory.)
    pending_regs: Option<PendingRegs>,
    /// The box of the starting image once the thread has started from it, kept for a pending GENERAL write (WN8).
    pub regs_spare: Option<FBox<[u64; 32]>>,
    /// The exception serial the thread waits for, if it is stopped for one (EX2).
    pub exc_pending: Option<u64>,
    /// Asleep in the park at the return to user mode, so that a suspend that finds it there knows it is not blocked in a call.
    pub parked: bool,
    /// The thread is leaving: its FP and vector records are being, or have been, taken for good ([`UserPart::leave_registers`], which alone sets it): no
    /// `thread_write_state` may make one again, and `thread_read_state` answers nothing (OLF2: the two hold only this lock between them).
    regs_gone: bool,
    /// What the thread holds, while an exception channel covers it, so that its fault is delivered with nothing allocated (OD155 (4), T257).
    pub exc_room: Option<FBox<crate::exception::ExcRoom>>,
    /// What the thread starts with (OLF1): written by its spawner before the record is published, taken by the thread at its first run.
    pub start: Option<crate::ThreadStart>,
    /// The thread's saved FP state, made at its first use of the unit (or a `thread_write_state`), and its vector state (OLF2).
    pub fp: Option<FBox<kcore::fp::FpThread>>,
    pub vec: Option<FBox<kcore::fp::VecThread>>,
    /// The records the first use (or a debugger's first write) of each unit takes for `fp` and `vec`, made with the thread before anything is charged or changed
    /// (T388, KT9: the first use allocates nothing, so it is never refused for want of memory). A record moves from here to `fp` or `vec` at the first use.
    pub fp_spare: Option<FBox<kcore::fp::FpThread>>,
    pub vec_spare: Option<FBox<kcore::fp::VecThread>>,
    /// The `channel_call`s the thread keeps (parked) for `channel_call_resume`, at most four (CALL3, OD421). Only the thread itself changes it (a park, a resume, its exit), under
    /// this lock, which comes before `OBJ`.
    pub calls: Option<kcore::fbox::FBox<kcore::parkedset::ParkedSet>>,
}

impl UThread {
    /// A thread's guarded fields at its start: its object, and a register image if it has not run yet.
    pub fn new(
        obj: Option<kcore::object::ObjId>,
        initial_regs: Option<FBox<[u64; 32]>>,
    ) -> UThread {
        UThread {
            obj,
            initial_regs,
            ..Default::default()
        }
    }
    /// A thread that starts SUSPENDED has its stop before its part exists (`UserPart::new` sets `stop_owed` from it).
    pub fn set_initial_suspend(&mut self, s: kcore::suspend::Suspend) {
        self.suspend = Some(s);
    }
    pub fn suspend(&self) -> Option<&kcore::suspend::Suspend> {
        self.suspend.as_ref()
    }
    pub fn has_pending_regs(&self) -> bool {
        self.pending_regs.is_some()
    }
    /// May another thread write this one's saved registers (`thread_write_state`, P16)? It is stopped, parked at the return to user mode, and not on
    /// its way out (a killed thread's marks stay up while it leaves). Asked, and acted on, in one hold of the thread's lock.
    pub fn registers_writable(&self) -> bool {
        !self.regs_gone
            && self
                .suspend
                .as_ref()
                .is_some_and(|s| s.stopped() && s.parked())
    }
    /// May another thread read them (`thread_read_state`)? It is stopped and not on its way out. Asked in the hold that copies them.
    pub fn registers_readable(&self) -> bool {
        !self.regs_gone && self.suspend.as_ref().is_some_and(|s| s.stopped())
    }
    /// The register writes left for the thread (read only: changes go through [`Locked`], which keeps `regs_owed`).
    pub fn pending_regs(&self) -> Option<&PendingRegs> {
        self.pending_regs.as_ref()
    }
}

/// The user part of one thread's record.
pub struct UserPart {
    /// The process the thread belongs to: immutable from the insert.
    pid: u64,
    /// A spawned thread starts with its own id in `a1` (a process's first thread with 0): filled in when the record is published.
    a1_is_tid: bool,
    /// A pending `thread_interrupt`: the next blocking wait that would sleep returns INTERRUPTED and takes the flag (`swap(false, Acquire)`).
    pub interrupt: AtomicBool,
    /// `suspend.is_some()`: the thread owes a stop at its next return to user mode or wait.
    pub stop_owed: AtomicBool,
    /// `pending_regs.is_some()`: the thread has register writes to apply to its own frame.
    pub regs_owed: AtomicBool,
    /// Scheduling flags (bit 0: round robin) set by `thread_set_sched`.
    pub sched_flags: AtomicU8,
    /// The thread has left (`UserState::unregister_thread`): the part stays in the table until the record is reaped, and answers nobody.
    pub ended: AtomicBool,
    /// The thread is on a page fault's path (OMM3, X7): set and cleared by the thread itself around its full fault, read by itself (its waits' copy sync and
    /// drain take switch points, never a preemption window, while it is set). `Relaxed`: the thread's own.
    pub in_fault: AtomicBool,
    /// The timer slack the thread was made with (its creator's: Linux's `default_timer_slack_ns`): what a `thread_set_sched` of slack 0 sets back. Set once, when the
    /// record is published, before anyone else can see it.
    slack_default: u64,
    /// The id of the call this thread's last `channel_call` or `channel_call_resume` kept (parked), for the call's reply to carry in `a3`; 0 for none (CALL3). Written and
    /// read by the thread itself.
    kept: core::sync::atomic::AtomicU64,
    state: Spin<UThread, HookMachine>,
}

impl UserPart {
    /// This thread's call was kept as `id` (0: it was not): what its reply carries in `a3` (CALL3).
    pub fn set_kept(&self, id: u64) {
        self.kept.store(id, core::sync::atomic::Ordering::Relaxed);
    }

    /// The id [`UserPart::set_kept`] left, and 0 after it.
    pub fn take_kept(&self) -> u64 {
        self.kept.swap(0, core::sync::atomic::Ordering::Relaxed)
    }

    /// The thread's end, for its saved register state (INVARIANTS FP4), in this order: the thread is marked leaving under its lock (a debugger's write or
    /// read holds that lock alone, so one before this hold has finished and one after it finds the thread gone, and makes no record, charge or published
    /// copy that nothing would take back); then `clear_copies` (what the lock-free return reads of the records); then `take` (the records themselves).
    pub fn leave_registers(&self, clear_copies: impl FnOnce(), take: impl FnOnce(&UserPart)) {
        self.lock().regs_gone = true;
        clear_copies();
        take(self);
    }

    /// A part for a thread of `pid` with the guarded fields `t` (its instance is set when the record is published, `published`).
    pub fn new(pid: u64, sched_flags: u8, a1_is_tid: bool, t: UThread) -> UserPart {
        let stop = t.suspend.is_some();
        let regs = t.pending_regs.is_some();
        UserPart {
            pid,
            a1_is_tid,
            interrupt: AtomicBool::new(false),
            stop_owed: AtomicBool::new(stop),
            regs_owed: AtomicBool::new(regs),
            sched_flags: AtomicU8::new(sched_flags),
            ended: AtomicBool::new(false),
            in_fault: AtomicBool::new(false),
            slack_default: kcore::sched2::DEFAULT_SLACK,
            kept: core::sync::atomic::AtomicU64::new(0),
            state: Spin::new(Class::Thread, 0, t),
        }
    }

    /// The thread's spare FP and vector records (`UThread::fp_spare`), put in before the record is published.
    pub fn set_spares(&mut self, fp: FBox<kcore::fp::FpThread>, vec: FBox<kcore::fp::VecThread>) {
        let t = self.state.get_mut();
        t.fp_spare = Some(fp);
        t.vec_spare = Some(vec);
    }

    /// The thread's set of kept calls (`UThread::calls`), made with the thread (WN2: a park takes no memory) and put in before the record is published.
    pub fn set_calls(&mut self, calls: FBox<kcore::parkedset::ParkedSet>) {
        self.state.get_mut().calls = Some(calls);
    }

    /// The record is being published under `tid`: the lock's instance is the thread id, and a spawned thread's `a1` is its tid. Before anyone else can see it.
    pub fn published(&mut self, tid: Tid) {
        self.state.set_instance(tid as u32);
        if self.a1_is_tid {
            if let Some(w) = self
                .state
                .get_mut()
                .initial_regs
                .as_deref_mut()
                .and_then(|r| r.get_mut(10))
            {
                *w = tid;
            }
        }
    }

    pub fn pid(&self) -> u64 {
        self.pid
    }

    /// The thread is made with timer slack `slack` (its creator's): what a `thread_set_sched` of slack 0 sets back. Before the record is published.
    pub fn set_slack_default(&mut self, slack: u64) {
        self.slack_default = slack;
    }

    /// The timer slack the thread was made with.
    pub fn slack_default(&self) -> u64 {
        self.slack_default
    }

    /// Take the thread's lock.
    pub fn lock(&self) -> Locked<'_> {
        Locked {
            part: self,
            g: self.state.lock(),
        }
    }

    /// Take the lock if it is free (the diagnostic reports: skip a thread whose lock is busy).
    pub fn try_lock(&self) -> Option<Locked<'_>> {
        self.state.try_lock().map(|g| Locked { part: self, g })
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// Own flag: has a `thread_interrupt` reached the thread? (No lock.) `SeqCst`: the sleeper's half of the store-buffering pair with the interrupter's
    /// wake (its park word's store, then this load: the load's leading fence orders them, PK1, `kcore/tests/thread_flags_concurrency.rs`).
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt.load(Ordering::SeqCst)
    }

    /// Take the flag (the thread's own wait ends INTERRUPTED): true if it was set.
    pub fn take_interrupt(&self) -> bool {
        self.interrupt.swap(false, Ordering::Acquire)
    }

    pub fn stop_owed(&self) -> bool {
        self.stop_owed.load(Ordering::Acquire)
    }

    pub fn regs_owed(&self) -> bool {
        self.regs_owed.load(Ordering::Acquire)
    }
}

/// A held `THREAD` lock: the guarded fields, and the changes of `suspend` and `pending_regs` that keep their flags.
pub struct Locked<'a> {
    part: &'a UserPart,
    g: Guard<'a, UThread, HookMachine>,
}

impl Deref for Locked<'_> {
    type Target = UThread;
    fn deref(&self) -> &UThread {
        &self.g
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut UThread {
        &mut self.g
    }
}

impl Locked<'_> {
    pub fn part(&self) -> &UserPart {
        self.part
    }

    pub fn suspend_mut(&mut self) -> Option<&mut kcore::suspend::Suspend> {
        self.g.suspend.as_mut()
    }

    /// The suspend state, made if the thread has none.
    pub fn suspend_entry(&mut self) -> &mut kcore::suspend::Suspend {
        kcore::suspend::owed_entry(&mut self.g.suspend, &self.part.stop_owed)
    }

    /// Drop the suspend state.
    pub fn suspend_remove(&mut self) -> Option<kcore::suspend::Suspend> {
        kcore::suspend::owed_remove(&mut self.g.suspend, &self.part.stop_owed)
    }

    /// Take the thread's pending register writes.
    pub fn take_pending_regs(&mut self) -> Option<PendingRegs> {
        let p = self.g.pending_regs.take()?;
        self.part.regs_owed.store(false, Ordering::Release);
        Some(p)
    }

    /// The pending register writes, empty ones if there are none (nothing is allocated).
    pub fn pending_regs_entry(&mut self) -> &mut PendingRegs {
        self.part.regs_owed.store(true, Ordering::Release);
        self.g.pending_regs.get_or_insert_with(PendingRegs::default)
    }

    /// The pending GENERAL image, to be written whole: in the box it has, else the thread's spare (`regs_spare`). A box is allocated only for a
    /// thread that was made with no starting image (a host test's bare thread): NO_MEMORY then, without memory.
    pub fn pending_general(&mut self) -> Result<&mut [u64; 32], Status> {
        let image = match self
            .g
            .pending_regs
            .as_mut()
            .and_then(|p| p.general.take())
            .or_else(|| self.g.regs_spare.take())
        {
            Some(image) => image,
            None => FBox::try_new([0; 32]).map_err(|_| Status::NoMemory)?,
        };
        Ok(self.pending_regs_entry().general.insert(image))
    }
}

/// How the syscall layer reaches the parts. The kernel's is the thread table; the host tests' is [`HostParts`].
pub trait PartDir: Sync + Send {
    /// Room for one more part (the host's directory; the kernel's record is made by its spawn, which made its room already): false when there is none.
    fn reserve(&self) -> bool;
    /// Run `f` on the part of `tid`, found with no lock (an epoch lookup), and say whether there was one (a kernel thread has none). A part that has `ended` is
    /// still found: the caller that cares asks [`UserPart::is_ended`] (`UserState::with_part` does).
    fn with(&self, tid: Tid, f: &mut dyn FnMut(&UserPart)) -> bool;
    /// Run `f` on every part, one at a time, in no order (a walk of the table under an epoch section).
    fn each(&self, f: &mut dyn FnMut(Tid, &UserPart));
    /// How many user threads have a part that has not ended.
    fn count(&self) -> usize;
    /// The part of a thread that was just spawned: the host's directory keeps it. The kernel's was handed to the record at the spawn (this is a no-op there).
    fn adopt(&self, tid: Tid, part: FBox<UserPart>);
    /// The thread ended (`unregister_thread`).
    fn forget(&self, tid: Tid);
}

/// The host tests' directory: a map of the parts (one thread of control: `klock::hostcell::Single`). Built only with the `host` feature, which only the crate's own
/// tests turn on (a dev-dependency on itself), so the kernel's build has neither this nor the cell.
#[cfg(feature = "host")]
pub struct HostParts {
    map: klock::hostcell::Single<kcore::fmap::FMap<Tid, FBox<UserPart>>>,
}

#[cfg(feature = "host")]
impl HostParts {
    pub fn new() -> HostParts {
        HostParts {
            map: klock::hostcell::Single::new(kcore::fmap::FMap::new()),
        }
    }
}

#[cfg(feature = "host")]
impl Default for HostParts {
    fn default() -> Self {
        HostParts::new()
    }
}

#[cfg(feature = "host")]
impl PartDir for HostParts {
    fn reserve(&self) -> bool {
        let mut m = self.map.borrow_mut();
        let n = m.len().saturating_add(1);
        m.reserve(n).is_ok()
    }
    fn with(&self, tid: Tid, f: &mut dyn FnMut(&UserPart)) -> bool {
        let m = self.map.borrow();
        match m.get(&tid) {
            Some(p) => {
                f(p);
                true
            }
            None => false,
        }
    }
    fn each(&self, f: &mut dyn FnMut(Tid, &UserPart)) {
        let m = self.map.borrow();
        for (t, p) in m.iter() {
            f(*t, p);
        }
    }
    fn count(&self) -> usize {
        self.map.borrow().len()
    }
    fn adopt(&self, tid: Tid, part: FBox<UserPart>) {
        falloc::Reserved::reserved(self.map.borrow_mut().insert_reserved(tid, part));
    }
    fn forget(&self, tid: Tid) {
        self.map.borrow_mut().remove(&tid);
    }
}

/// Run `f` with the part of the live user thread `tid` (a kernel thread, an unknown id and an ended thread have none): `None` then. No lock.
pub fn with_part<R>(dir: &dyn PartDir, tid: Tid, f: impl FnOnce(&UserPart) -> R) -> Option<R> {
    let mut f = Some(f);
    let mut out = None;
    dir.with(tid, &mut |p| {
        if !p.is_ended() {
            if let Some(f) = f.take() {
                out = Some(f(p));
            }
        }
    });
    out
}

/// Run `f` with the part of the live user thread `tid` and its lock held.
pub fn with_thread<R>(
    dir: &dyn PartDir,
    tid: Tid,
    f: impl FnOnce(&mut Locked<'_>) -> R,
) -> Option<R> {
    with_part(dir, tid, |p| {
        let mut g = p.lock();
        // (re-checked under the lock: a thread that ended in between answers nobody)
        if p.is_ended() {
            return None;
        }
        Some(f(&mut g))
    })
    .flatten()
}
