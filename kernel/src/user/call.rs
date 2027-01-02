//! The context of one system call that runs with **no `OBJ0`** (ORG4), and its end.
//!
//! A call over the registry takes `&Registry` (kept for good, [`registry`]), the caller's handle table through the header the process table publishes
//! ([`proc_head`], found with no lock in an epoch read section: the caller is a thread of the process, so the process lives for the call), and a section
//! of its own for what it collects: its wakes, the notes of the handles it removed, the references it could not give back, its list of destructions
//! (`kcore::observe::Section`). The section is a hart's spare, taken at the call's start and put back at its end ([`CallCx::new`], [`call_end`]). **A wait
//! that can sleep runs on its thread's own section instead** ([`CallCx::own`], WN3): made with the thread, so the call is never refused for memory, holds
//! nothing of the hart's while it sleeps and makes nothing when it wakes. It has room for four removed-handle notes and references and none for thread ids
//! (every wake it collects goes on its chain), so no call that moves a handle runs on it.
//!
//! **There is one `CallCx` per system call** (`trap::syscall` makes it): `dispatch_call` passes it to every route the call takes, across the retries
//! (a reclaim pass, a fence, a wait for room). [`call_end`] is the call's one end: the bindings of the handles it removed end, the wakes are made after
//! every lock, the destructions it began are paid in slices with no lock held, the heap's and the epoch's safe points are passed.

use super::*;
use kcore::fbox::FBox;
use kcore::observe::Section;

/// The handle-table cell and the job of process `pid`, from its header with no lock (a pin of the kernel's domain): the caller's own, so the cell lives as long as the caller's
/// call (a process is torn down only after its last thread has ended). `None`: the process is not in the table (it is being torn down).
pub(super) fn own_cell(pid: u64) -> Option<(*const klock::htcell::HtCell, JobId)> {
    let was = irq::save_and_disable();
    let r = {
        let pin = klock::kdomain::pin();
        proc_head(pid, &pin).map(|h| (h.handles_in(&pin) as *const klock::htcell::HtCell, h.job()))
    };
    irq::restore(was);
    r
}

/// What [`CallCx::park`] left to put back.
pub(super) struct Parked(Option<kcore::object::RoomWait>);

/// What one converted call knows of itself.
pub(super) struct CallCx {
    /// The calling process (0: a kernel thread's context).
    pub pid: u64,
    /// The caller's handle-table cell, from the process's header.
    ht: *const klock::htcell::HtCell,
    /// The caller's address space (a share, taken when the call begins).
    aspace: Option<alloc::sync::Arc<klock::aslock::AsCell>>,
    /// The job the caller's new objects are charged to.
    pub job: JobId,
    /// The call's section: its answer, its list of destructions, its shortage note.
    sec: Option<FBox<Section>>,
    /// A creating call's wait for room across the retries of one call (U5; `trap::room_decide`, `room_restart`).
    pub room: kcore::object::RoomWait,
}

impl CallCx {
    /// The context of the calling thread's next call. `BadState`: a kernel thread, or a process the table does not hold (the caller's process is being
    /// torn down: it makes no more calls); `NoMemory`: no memory for the call's section.
    #[inline(never)]
    pub(super) fn new() -> Result<CallCx, Status> {
        CallCx::over(take_section)
    }

    #[inline(never)]
    fn over(take: fn() -> Option<FBox<Section>>) -> Result<CallCx, Status> {
        let caller = Caller::find()?;
        registry().ok_or(Status::BadState)?;
        let mut sec = take().ok_or(Status::NoMemory)?;
        if sec.fit_call().is_err() {
            give_section(sec);
            return Err(Status::NoMemory);
        }
        Ok(caller.with(sec))
    }

    /// The context of a wait that can sleep, over the calling thread's own section (WN3): nothing is made and nothing can be refused. `None`: a kernel
    /// thread, or the section is out already (a call on it is under way).
    #[inline(never)]
    pub(super) fn own() -> Option<CallCx> {
        let caller = Caller::find().ok()?;
        Some(caller.with(thread::own_sec_take()?))
    }

    /// The wakes the call has collected are made now: they wait on the answer's chain, which crosses no sleep and no preemption point (WN3), and the
    /// call is about to sleep, take a preemption point or be made again.
    pub(super) fn wake_before_waiting(&mut self) {
        self.wake_now();
    }

    /// The call's preemption point (`irq::window()`): the wakes collected so far are made first, so that no wake waits while the thread is off its hart.
    /// **Every window of a function that holds a call's context goes through here** (`scripts/check_docs.py`, WINDOWS): a raw `irq::window()` is for code
    /// that can have no answer with wakes on it, or whose caller has delivered them.
    pub(super) fn window(&mut self) {
        self.wake_before_waiting();
        crate::irq::window();
    }

    /// The call goes on over the calling thread's own section (WN3: `channel_reply_wait`'s wait half): the section it has been on is ended first, as
    /// [`call_end`] ends a call (what it owes is paid before the sleep, not after it), and the caller's process is the one already found, so nothing can
    /// refuse. A thread with no own section to give (a defect) keeps the one it has.
    pub(super) fn go_to_own(&mut self) {
        if self.sec().own_of_thread() {
            self.wake_now();
            return;
        }
        let Some(own) = thread::own_sec_take() else {
            debug_assert!(false, "a user thread in a wait has its own section");
            return;
        };
        if let Some(sec) = self.sec.take() {
            end_section(sec, self.pid == 0, None);
        }
        self.sec = Some(begin_section(own));
        self.room = kcore::object::RoomWait::default();
    }

    /// **Before a sleep that waits for something a program controls** (a pager's page or leave, a walk's fence, a REPLACE's end, a reply, the room swap
    /// makes): the call holds nothing of its hart's and nothing that grows with the machine while it sleeps (WN3 for every such sleep, not only a wait's).
    /// The section it is on is ended as [`call_end`] ends a call, so what it collected is settled and not dropped, and the call goes on over its thread's
    /// own. [`CallCx::unpark`] after the wait, only if the call still has to collect what an own section cannot. Nothing is refused here.
    #[must_use]
    pub(super) fn park(&mut self) -> Parked {
        if self.pid == 0 || self.sec().own_of_thread() {
            self.wake_before_waiting();
            return Parked(None);
        }
        let room = self.room;
        self.go_to_own();
        // (a thread with no own section stays on its full one: nothing to take again)
        if !self.sec().own_of_thread() {
            return Parked(None);
        }
        #[cfg(feature = "fault-alloc")]
        crate::heap::faultalloc::at_parked_wait();
        Parked(Some(room))
    }

    /// After the wait of [`CallCx::park`]: a section with a call's full rooms again, for a call that is **about to be made again from its saved arguments**
    /// (it has had no effect). `Err`: there is none to be had; the call is still on its own section and answers NO_MEMORY.
    pub(super) fn unpark(&mut self, parked: Parked) -> Result<(), kcore::fmap::NoMem> {
        let Some(room) = parked.0 else {
            return Ok(());
        };
        self.go_to_full()?;
        // (the wait for room that the section before decided on is still the call's: U5, `room_restart`)
        self.room = room;
        Ok(())
    }

    /// The call leaves its thread's own section for one with the rooms a reply's take needs (WN6: up to `MAX_MSG_HANDLES` notes, where the own
    /// section has four): the new one is in hand and fitted before the own section is ended as [`call_end`] ends a call. `Err`: there is none to
    /// be had, and the call is still on its own section. No wait and no second try.
    #[inline(never)]
    pub(super) fn go_to_full(&mut self) -> Result<(), kcore::fmap::NoMem> {
        // (`debug_stat` 447, a `fault-alloc` kernel's test: the calling thread finds no section here)
        #[cfg(feature = "fault-alloc")]
        if crate::heap::faultalloc::no_section() {
            return Err(kcore::fmap::NoMem);
        }
        registry().ok_or(kcore::fmap::NoMem)?;
        let mut sec = take_section().ok_or(kcore::fmap::NoMem)?;
        if sec.fit_call().is_err() {
            give_section(sec);
            return Err(kcore::fmap::NoMem);
        }
        // (the new section is in hand: what the own one's end has to reap and pay is paid on it, not on a third)
        if let Some(own) = self.sec.take() {
            end_section(own, false, Some(&mut sec));
        }
        self.sec = Some(begin_section(sec));
        thread::hold_hart_section(true);
        self.room = kcore::object::RoomWait::default();
        Ok(())
    }

    /// The context for the end of something that has happened (a fault to deliver, a call to finish, WN5) when [`CallCx::new`] was refused: the
    /// thread's own section ([`CallCx::own`]) at once, [`CallCx::new_patient`]'s wait only for a thread with none to give. The caller calls
    /// `new` itself first: it is deep (KT13).
    pub(super) fn own_or_patient() -> Result<CallCx, Status> {
        CallCx::own().map_or_else(CallCx::new_patient, Ok)
    }

    /// [`CallCx::new`] and then `hand_over`, in one stretch with interrupts off: for a caller that holds a hot answer's buffers and gives them up in
    /// `hand_over`, so that no thread leaves its hart with those and a section (HR2).
    pub(super) fn new_with(hand_over: &mut dyn FnMut(&mut CallCx)) -> Result<CallCx, Status> {
        irq::off(|| {
            // (beside the buffers `hand_over` gives up: interrupts off from the take to their give back)
            CallCx::over(take_section_beside).map(|mut cx| {
                hand_over(&mut cx);
                cx
            })
        })
    }

    /// `new` for the end of a call that has been answered (a hot call the full path finishes): what it owes cannot be dropped for want
    /// of memory (a note dropped is a reference leaked, a registration left), so a refusal for memory is tried again until it succeeds: first after a preemption
    /// point (256 times; other threads free memory meanwhile: a pass of the collector, a teardown), then after a sleep of a millisecond. A call whose process is being
    /// killed stops waiting (a teardown waits for its threads, so a thread that waited on would hold up the memory that would free it): the caller then gives up its
    /// notes by the means that need no section (`finish_without_cx`). `Err` is only that, or `BadState` (a kernel thread).
    pub(super) fn new_patient() -> Result<CallCx, Status> {
        CallCx::patient(&mut CallCx::new)
    }

    /// [`CallCx::new_patient`] with [`CallCx::new_with`]'s `hand_over`, run once, on the section the wait ended with.
    pub(super) fn new_patient_with(
        hand_over: &mut dyn FnMut(&mut CallCx),
    ) -> Result<CallCx, Status> {
        CallCx::patient(&mut || CallCx::new_with(hand_over))
    }

    /// The wait of [`CallCx::new_patient`] around `make`.
    fn patient(make: &mut dyn FnMut() -> Result<CallCx, Status>) -> Result<CallCx, Status> {
        let mut tries = 0u32;
        loop {
            match make() {
                Err(Status::NoMemory) => {
                    if super::lifecycle::killed_now().is_some() {
                        return Err(Status::NoMemory);
                    }
                    // (garbage may hold the memory: the collector is asked, and a preemption point lets it run)
                    super::collector::kick();
                    if tries < 256 {
                        tries = tries.saturating_add(1);
                        irq::window();
                    } else {
                        thread::bounded_sleep(|| thread::sleep_ns(1_000_000));
                    }
                }
                r => return r,
            }
        }
    }

    /// The caller's handle table.
    pub(super) fn ht(&self) -> &klock::htcell::HtCell {
        // SAFETY: the cell is the caller's process's, found in its header; the caller is a thread of that process, in this call, and a process is torn down
        // only after its last thread has ended, so the cell lives as long as `self` (the call).
        unsafe { &*self.ht }
    }

    /// The caller's address space.
    #[allow(clippy::expect_used)] // INVARIANT: only a kernel thread's context has none, and no route that reads a space is taken by one
    pub(super) fn aspace(&self) -> &alloc::sync::Arc<klock::aslock::AsCell> {
        self.aspace.as_ref().expect("a user call has a space")
    }

    /// The context of a kernel thread's operation on the kernel's own handle table (E1 to E15, U1): the table is the kernel's `HT` (the last instance), there is
    /// no process and no space, and the objects it makes are the root job's. `NoMemory`: no memory for the section.
    pub(super) fn kernel() -> Result<CallCx, Status> {
        registry().ok_or(Status::BadState)?;
        let mut sec = take_section().ok_or(Status::NoMemory)?;
        if sec.fit_call().is_err() {
            give_section(sec);
            return Err(Status::NoMemory);
        }
        sec.put_dying(thread::dying_get());
        thread::dying_put(kcore::dying::Dying::new());
        Ok(CallCx {
            pid: 0,
            ht: ktable() as *const klock::htcell::HtCell,
            aspace: None,
            job: JobId::ROOT,
            sec: Some(sec),
            room: kcore::object::RoomWait::default(),
        })
    }

    /// The registry with the call's section, and the caller apart from it (split borrows).
    #[allow(clippy::expect_used)] // INVARIANT: as `sec` and `objs`
    pub(super) fn split(&mut self) -> (ipc::Kobjs<'_>, trap::Caller<'_>) {
        let CallCx {
            ht,
            aspace,
            job,
            sec,
            ..
        } = self;
        // SAFETY: as `ht`.
        let handles = unsafe { &**ht };
        let sec = sec.as_mut().expect("the call's section");
        (
            ipc::Kobjs::new(registry().expect("the registry"), sec),
            trap::Caller {
                handles,
                job: *job,
                aspace: aspace.as_ref().expect("a user call has a space"),
            },
        )
    }

    /// The call's section.
    #[allow(clippy::expect_used)] // INVARIANT: taken out only by `call_end`, which consumes the context
    pub(super) fn sec(&mut self) -> &mut Section {
        self.sec.as_mut().expect("the call's section")
    }

    /// Make the wakes the call has collected now (a `channel_call` wakes the server before it sleeps for the reply): every woken thread is runnable before any of
    /// them runs; the call's end finds the answer empty. With notes of removed handles or references owed in it, the wakes alone are made and those
    /// stay for the section's end (`settle`), which ends what was made through those handles.
    #[allow(clippy::expect_used)] // INVARIANT: `CallCx::new` found the registry
    pub(super) fn wake_now(&mut self) {
        let reg = registry().expect("the registry");
        let mut objs = self.objs();
        let ans = objs.answer();
        if ans.gone().is_empty() && ans.release().is_empty() {
            wake_answer(reg, ans);
        } else {
            wake_threads(reg, ans);
        }
    }

    /// The send half of a call that goes on to sleep on this section ends: what was made through the handles it sent ends now (at the send, as for
    /// a `channel_write`), what that owes is paid, and the wakes are made, with no room for them kept through the sleep. A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::expect_used)] // INVARIANT: `CallCx::new` found the registry, and the section is taken out only by `call_end`
    pub(super) fn end_send(&mut self) {
        let reg = registry().expect("the registry");
        let sec = self.sec.as_mut().expect("the call's section");
        settle(reg, sec);
        pay(sec, false);
        // (what the payment's destructions left to be reaped, as at a section's end: no call leaves it through a sleep)
        super::wake::notify_on(sec);
    }

    /// One round of the collector's work lent by a creating call that is short of room, and what it left to pay, on the call's own section (HR2): the
    /// thread takes no second one. A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::expect_used)] // INVARIANT: taken out only by `call_end`, which consumes the context
    pub(super) fn help_collector(&mut self) {
        let sec = self.sec.as_mut().expect("the call's section");
        super::collector::help(sec);
        super::wake::notify_on(sec);
        // (the decision this round serves is in `room`; a shortage noted while paying is not the next try's)
        let _ = sec.take_short();
    }

    /// The registry with the call's section: what the calls over objects take.
    #[allow(clippy::expect_used)] // INVARIANT: `CallCx::new` found the registry
    pub(super) fn objs(&mut self) -> ipc::Kobjs<'_> {
        ipc::Kobjs::new(registry().expect("the registry"), self.sec())
    }
}

/// The calling thread's process, as a context holds it: the part of a context made before its section is in hand.
struct Caller {
    pid: u64,
    ht: *const klock::htcell::HtCell,
    aspace: alloc::sync::Arc<klock::aslock::AsCell>,
    job: JobId,
}

impl Caller {
    /// `BadState`: a kernel thread, or a process the table does not hold.
    fn find() -> Result<Caller, Status> {
        let pid = own_pid().ok_or(Status::BadState)?;
        let aspace = proc_space(pid).ok_or(Status::BadState)?;
        let (ht, job) = own_cell(pid).ok_or(Status::BadState)?;
        Ok(Caller {
            pid,
            ht,
            aspace,
            job,
        })
    }

    fn with(self, sec: FBox<Section>) -> CallCx {
        thread::hold_hart_section(!sec.own_of_thread());
        let sec = begin_section(sec);
        CallCx {
            pid: self.pid,
            ht: self.ht,
            aspace: Some(self.aspace),
            job: self.job,
            sec: Some(sec),
            room: kcore::object::RoomWait::default(),
        }
    }
}

/// A call's section at its beginning: the thread's own list of destructions is the call's, held by the section, and the call's end pays it.
fn begin_section(mut sec: FBox<Section>) -> FBox<Section> {
    sec.put_dying(thread::dying_get());
    thread::dying_put(kcore::dying::Dying::new());
    sec
}

/// The call's context as the device-domain layer sees it (ODV3: `arch::iommu::CallEnv`): the registry with the call's section, the caller's table cell and job. A
/// wrapper so that the context itself stays private to the user layer.
pub(crate) struct DevCx<'a>(&'a mut CallCx);

impl<'a> DevCx<'a> {
    pub(super) fn new(cx: &'a mut CallCx) -> DevCx<'a> {
        DevCx(cx)
    }

    /// Has the caller's process been told to end (its `killed` word: a read with no lock, `lifecycle::killed_now`)?
    pub(crate) fn killed(&self) -> bool {
        super::lifecycle::killed_now().is_some()
    }

    /// The registry with the call's section, the caller's handle-table cell (not locked) and the caller's job.
    pub(crate) fn parts(&mut self) -> (ipc::Kobjs<'_>, &klock::htcell::HtCell, JobId) {
        let (objs, caller) = self.0.split();
        (objs, caller.handles, caller.job)
    }
}

/// This hart's spare section, or a new one (a hart's first call: kept after). The thread holds no other full section (`thread::note_full_section`).
#[track_caller]
fn take_section() -> Option<FBox<Section>> {
    let sec = spare_section();
    if sec.is_some() {
        thread::note_full_section(true);
    }
    sec
}

/// [`take_section`] beside what the thread holds, for a caller that keeps interrupts off until it has given one back (`thread::note_section_beside`).
#[track_caller]
fn take_section_beside() -> Option<FBox<Section>> {
    let sec = spare_section();
    if sec.is_some() {
        thread::note_section_beside();
    }
    sec
}

fn spare_section() -> Option<FBox<Section>> {
    let spare = irq::off(|| crate::percpu::this().cold_sec.take());
    spare.or_else(new_section)
}

#[cold]
#[inline(never)]
fn new_section() -> Option<FBox<Section>> {
    #[cfg(feature = "fault-alloc")]
    crate::heap::faultalloc::SECTIONS_MADE.fetch_add(1, Ordering::Relaxed);
    FBox::try_new_with(Section::new).ok()
}

/// What a section's work leaves to be done once it ends: the bindings made through the handles it removed end, the references it could not give back
/// go on its dying list, and the wakes it collected are made (after every lock, as one batch). A frame of its own (KT13).
#[inline(never)]
fn settle(reg: &kcore::object::Registry<ipc::KObj>, sec: &mut FBox<Section>) {
    // (on a kernel thread too, no preemption point between a wake's collection here and its delivery: the answer may hold wakes on its chain)
    let flush = irq::off(|| settle_section(reg, sec));
    // (AVR1: a read took a message from a pager's request channel that carried the flush mark: the requests the full channel refused are written now, after the
    // call's locks, in this context, at most the room the read made: `capped(EXC_QUEUE_MSGS)`. Only here and in `hot::deliver`: `wake_answer` is also made
    // mid-call (`wake_now`) and by a wait's registration, where no lock-taking work belongs)
    if flush != 0 {
        super::pagers::flush_marked(flush);
    }
}

/// [`settle`]'s part with interrupts off: the flush mark, taken. A frame of its own (KT13).
#[inline(never)]
fn settle_section(reg: &kcore::object::Registry<ipc::KObj>, sec: &mut FBox<Section>) -> u32 {
    let mut objs = ipc::Kobjs::new(reg, sec);
    // bindings made through a handle that was removed end (L21c); the ports they leave are settled, so their pollers are in the answer
    if objs.gone_pending() {
        let gone = objs.take_gone();
        // (the ledger lazily: the bindings' objects are taken between their credits, as in a legacy section)
        let mut jobs = kmem::lazy_jobs();
        crate::heap::nofail(|| ipc::end_bindings_made_through(&mut objs, &mut jobs, &gone));
        objs.put_gone(gone);
    }
    // the references the call could not give back go on its list, paid below
    let owed: alloc::vec::Vec<kcore::object::ObjId> = {
        let ans = objs.answer();
        // (the references are owed and cannot be dropped: the list's room comes from the class-N reserve if it must)
        crate::heap::nofail(|| ans.release().iter().copied().collect())
    };
    for o in owed {
        objs.release_later(o);
    }
    // the wakes: every woken thread is runnable before any of them runs (T62), then the reschedule they asked for is the caller's next preemption point
    wake_answer(reg, objs.answer());
    objs.answer().take_flush()
}

/// A section for work that cannot be refused (a thread's end, a teardown, a cleanup, a payment): the hart's spare, or a new one from the class-N
/// reserve. Its room for removed-handle notes is made if there is memory for it. The thread holds no other full section.
#[track_caller]
pub(super) fn ending_section() -> FBox<Section> {
    let sec = take_section().unwrap_or_else(|| {
        let sec = reserve_section();
        thread::note_full_section(true);
        sec
    });
    fit_ending(sec)
}

/// [`ending_section`] beside what the thread holds: [`with_section`]'s, which keeps interrupts off until it has given it back.
#[track_caller]
fn ending_section_beside() -> FBox<Section> {
    let sec = take_section_beside().unwrap_or_else(|| {
        let sec = reserve_section();
        thread::note_section_beside();
        sec
    });
    fit_ending(sec)
}

#[allow(clippy::expect_used)] // INVARIANT: a section is small, and the class-N reserve is there for what cannot be refused (KT9)
fn reserve_section() -> FBox<Section> {
    crate::heap::nofail(|| FBox::try_new_with(Section::new).ok()).expect("a section")
}

#[allow(clippy::expect_used)] // INVARIANT: as `reserve_section`
fn fit_ending(mut sec: FBox<Section>) -> FBox<Section> {
    if sec.fit_call().is_err() {
        // (the work cannot be refused, and closes handles that ports may bind through: room for some notes comes from the class-N reserve,
        // and a teardown's slice is no bigger than that, T417)
        crate::heap::nofail(|| sec.fit_notes()).expect("room for a few notes");
    }
    sec
}

/// The section back where it came from: a thread's own to its thread (the caller's: a context lives on one thread), its rooms kept; else to this hart
/// (the hart's own if it has none; another is dropped, with no lock held).
pub(super) fn give_section(mut s: FBox<Section>) {
    s.clear_call();
    if s.own_of_thread() {
        thread::own_sec_put(s);
        return;
    }
    thread::note_full_section(false);
    // (HR2: nothing grew it past what its thread is charged for)
    debug_assert!(s.note_room() <= kcore::observe::SECTION_GONE);
    // (WN6: a call that slept and had no reply to take made no refit. The spare is made whole again if there is memory for it at once, so that a
    // thread's end or a teardown that takes it has its notes' room)
    if s.room_given() {
        let _ = s.fit_call();
    }
    drop(irq::off(|| crate::percpu::this().cold_sec.put(s)));
}

/// Run `f` over the process table and a section of its own, with **no `OBJ0`**, interrupts off (OLF3): the work of a thread's end, of a teardown's
/// step or of a cleanup, which is no system call's. The thread's dying list is the section's while `f` runs and the thread's again after, with what
/// `f` released on it; the caller pays it (`wake::notify`, `wake::pay_dying`). The section's end makes its wakes, and this is a safe point of the
/// epoch. A frame of its own (KT13).
#[allow(clippy::expect_used)] // INVARIANT: the registry exists once a user thread does
#[inline(never)]
pub(super) fn with_section<R>(f: impl FnOnce(&mut ksys::ProcCx<'_>) -> R) -> R {
    let reg = registry().expect("the registry");
    let r = irq::off(|| {
        let mut sec = ending_section_beside();
        sec.put_dying(thread::dying_get());
        thread::dying_put(kcore::dying::Dying::new());
        let r = f(&mut ksys::ProcCx {
            shared: super::shared(),
            sec: &mut sec,
        });
        settle(reg, &mut sec);
        thread::dying_put(sec.take_dying());
        if crate::ledger::PRESSURE.moved() {
            super::collector::kick();
        }
        give_section(sec);
        r
    });
    epoch_safe_point();
    r
}

/// The end of a call (ORG4; the one "caller with no `OBJ0`" of the plan): the bindings made through the handles the call removed end, the references it
/// could not give back are released, the wakes it collected are made (after every lock, as one batch), the collector is asked for when the pressure level
/// moved, the destructions it began are paid with no lock held (`pay`), the reaps and the teardowns the payment left are run (`notify`), and the epoch's safe
/// point is passed. Gives the section back to the hart.
#[inline(never)]
pub(super) fn call_end(mut cx: CallCx) {
    let kernel = cx.pid == 0;
    if let Some(sec) = cx.sec.take() {
        end_section(sec, kernel, None);
    }
}

/// [`call_end`]'s work on the call's section (a frame of its own: KT13).
#[inline(never)]
fn end_section(mut sec: FBox<Section>, kernel: bool, beside: Option<&mut FBox<Section>>) {
    if let Some(reg) = registry() {
        settle(reg, &mut sec);
        // (`wait-audit`: on a one-hart boot, at the end of every full call, no registered observer has a true predicate. Nothing
        // keeps another hart from being half way through a change while the audit walks the registry, so it is not made then)
        #[cfg(feature = "wait-audit")]
        #[allow(clippy::panic)]
        // INVARIANT: a debug feature (wait-audit): a wait with no observer is a defect
        if crate::smp::started() == 1 {
            let audit = crate::irq::off(|| ipc::Kobjs::new(reg, &mut sec).obs_audit_waiting());
            if let Err(e) = audit {
                panic!("wait-audit: {e}");
            }
        }
    }
    if crate::ledger::PRESSURE.moved() {
        super::collector::kick();
    }
    let _ = pay(&mut sec, false);
    // (a kernel context never set the flag)
    let harts = !sec.own_of_thread() && !kernel;
    // (KLIM1: a destruction that freed a job's record left its slot for the collector's unlink; the setter cannot kick, so the end of the payment does)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
    give_section(sec);
    if harts {
        thread::hold_hart_section(false);
    }
    // (the reaps of the deaths of watched peers and the teardowns kills left: no call does the work another call left, WOB2; and the heap's safe point. Not on a
    // page fault's path (OMM3, X7: a pager wait's tick that closed a dead pager's end): that work takes windows and locks, and is left to the next call's
    // tail)
    if !super::calls::on_fault_path() {
        match beside {
            Some(held) => super::wake::notify_on(held),
            None => notify(),
        }
    }
    epoch_safe_point();
}

/// The wakes the answer collected, made with no object lock held (interrupts on or off, as the caller's context), and the answer emptied.
pub(super) fn wake_answer(
    reg: &kcore::object::Registry<ipc::KObj>,
    ans: &mut kcore::observe::Answer,
) {
    wake_threads(reg, ans);
    ans.clear();
}

/// [`wake_answer`]'s wakes alone: the removed-handle notes and the references in the answer stay for `settle`. What a section does before a
/// preemption point or a sleep, since an answer's chain must cross neither (`Answer::drain_wakes`).
pub(super) fn wake_threads(
    reg: &kcore::object::Registry<ipc::KObj>,
    ans: &mut kcore::observe::Answer,
) {
    // (one section for all the wakes: a chain's records are this answer's alone, so no preemption point may come between them)
    irq::off(|| {
        let sync = crate::percpu::this()
            .wake_sync
            .swap(false, Ordering::Relaxed);
        crate::heap::nofail(|| thread::wake_chain_quiet(ans, reg.shared().recs(), sync));
    });
}

/// One slice of `pay`: the units given back, and whether more is left in the list. A frame of its own (KT13: the object's body is large).
#[inline(never)]
fn pay_slice(
    reg: &kcore::object::Registry<ipc::KObj>,
    sec: &mut FBox<Section>,
) -> (usize, bool, u8) {
    let mut obj: Option<ipc::KObj> = None;
    // (the slice's wakes are made in its own section: the cleanup below may sleep, and a kernel thread may be preempted)
    let out = irq::off(|| {
        let mut objs = ipc::Kobjs::new(reg, sec);
        let out = objs.dying_step(kcore::object::RELEASE_UNITS, &mut obj);
        wake_threads(reg, objs.answer());
        out
    });
    if let Some(o) = obj {
        // (the cleanup's sections install the thread's list: it is the call's for as long as the cleanup runs)
        thread::dying_put(sec.take_dying());
        wake::destroyed(o, sec);
        sec.put_dying(thread::dying_get());
        thread::dying_put(kcore::dying::Dying::new());
    }
    (out.units, out.more, out.dead_peers)
}

/// Pay the call's list of destructions to the end, with no lock held (ORG1): each slice is up to `RELEASE_UNITS` references given back, the bodies finished or one
/// object's cleanup taken out (`wake::destroyed`, which takes the locks its kind needs, each in its own section), and a preemption point (KW1) passes between
/// slices. While a cleanup runs, the list is the thread's own (`thread::dying_put`): what the cleanup releases is added to it, and the loop takes the list whole
/// again. A call that is paying already, further up its thread's stack, leaves the list to it.
#[inline(never)]
pub(super) fn pay(sec: &mut FBox<Section>, force: bool) -> u64 {
    let Some(reg) = registry() else {
        return 0;
    };
    if sec.dying().is_quiet() && !force {
        return 0;
    }
    if !thread::paying_enter() {
        // (the thread pays further up: its list is the thread's again)
        thread::dying_put(sec.take_dying());
        return 0;
    }
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    let mut slices = 0u64;
    let mut dead = 0u8;
    loop {
        let (units, more, d) = pay_slice(reg, sec);
        dead |= d;
        // (what the slice's releases woke, and the references it could not give back, before the next slice)
        settle(reg, sec);
        if units > 0 {
            slices = slices.saturating_add(1);
            wake::publish_slice();
        }
        if !more && sec.dying().is_quiet() {
            break;
        }
        // (what the slice retired goes back now: a payment of many slices reaches no other safe point)
        super::drain_epoch_bag();
        // (KW1: a preemption point between two slices; a switch point on a page fault's path, X7: a pager wait's tick that closed a dead pager's end)
        super::calls::slice_point();
    }
    // (the last slice's too)
    super::drain_epoch_bag();
    thread::paying_leave();
    crate::census::set_path_off(was);
    // (AVR1, OD417: the payer whose destructions took the last reader of a pager's request channel (and only that payer: its list's mask, `StepOut::dead_peers`)
    // carries the pagers' deaths out here, **with no lock held**: their waiters are answered before the call returns. A payer that paid further up
    // leaves its list, and so its mask, to that loop)
    if dead & (1u8 << kcore::object::CLOSE_PAGER) != 0 {
        super::pagers::pagers_reap();
    }
    // (KLIM1: as `call_end`: a payment outside a call's end, `pay_dying`'s, wakes the collector for the unlinks it left)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
    slices
}
