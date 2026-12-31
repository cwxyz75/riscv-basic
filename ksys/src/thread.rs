//! Thread creation (TS3c, AB5): `thread_spawn` over the user-mode state, with what the machine decides (the creating thread's priority) passed in
//! and what the machine does (spawning the kernel thread) left to the caller, which gets back a [`Spawn`].

use crate::{AsProcCx, PartDir, ProcCx, ProcInner, Process, Shared, ThreadStart, UserState};
use abi::rights::{ProcessRights, Rights};
use abi::status::Status;
use abi::Handle;
use kcore::ipc::{self, Quota};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::job::{JobError, JobId, Jobs, Payer, THREAD_RECORD_BYTES};
use kcore::object::ObjId;
use kcore::pagetable::{Perms, PhysMem};
use kcore::usercopy::read_versioned_in;
use kcore::vmofam::MemAccess;

/// Frames in a kernel stack.
pub const KSTACK_PAGES: u64 = abi::layout::KSTACK_BYTES / 4096;

/// What the caller does after `thread_spawn`: spawn the kernel thread at priority `prio`, and return `handle`.
pub struct Spawn {
    /// A process's first thread: where the system library's text is, from its base (`a2` in the image): `process_start_commit` writes it into the
    /// process with the entry and argument. (Offsets, not the range: the record stays small for KT13's frames.)
    pub first: Option<(u32, u32)>,
    pub handle: u64,
    pub prio: u8,
    /// The thread was made SUSPENDED: its spawner registers it stopped (`thread_registered_by_spawner`).
    pub suspended: bool,
    /// What the spawner records once it has the tid (`thread_registered_by_spawner`): the process, the thread object, the stack, round robin, and
    /// the register image the thread will start from (made, with the rest of the room, before anything changed: KT9).
    pub pid: u64,
    pub obj: Option<ObjId>,
    pub stack: Option<crate::SpawnStack>,
    pub rr: bool,
    /// Does `a1` carry the tid (a spawned thread) or 0 (a process's first thread)?
    pub spawned: bool,
    pub image: Option<kcore::fbox::FBox<[u64; 32]>>,
    /// The room for the thread's user part (`UserState::reserve_thread`, made with the rest before anything changed): [`Spawn::take_part`] builds the part in it.
    pub room: Option<kcore::fbox::Room<crate::part::UserPart>>,
    /// The room for the thread's exceptions, made by the call when an exception channel covers its process (OD155 (4), T257): the spawner installs
    /// it with the record. A spawner that cannot register the thread gives it back (`exception::room_release`).
    pub exc_room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
}

// (by hand: the room for the part is compared by whether it is there)
impl PartialEq for Spawn {
    #[inline(never)]
    fn eq(&self, o: &Spawn) -> bool {
        self.handle == o.handle
            && self.prio == o.prio
            && self.suspended == o.suspended
            && self.pid == o.pid
            && self.obj == o.obj
            && self.stack == o.stack
            && self.rr == o.rr
            && self.spawned == o.spawned
            && self.image == o.image
            && self.room.is_some() == o.room.is_some()
            && self.exc_room == o.exc_room
    }
}
impl Eq for Spawn {}

// (by hand, not derived: the derived `fmt` builds arrays of every field's name and value, over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for Spawn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("Spawn");
        debug_spawn_0(self, &mut d);
        debug_spawn_1(self, &mut d);
        d.finish()
    }
}

/// Fields of `Spawn`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_spawn_0(s: &Spawn, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("start_sp", &s.word(1));
    d.field("handle", &s.handle);
    d.field("prio", &s.prio);
    d.field("suspended", &s.suspended);
    d.field("pid", &s.pid);
    d.field("obj", &s.obj);
}

/// Fields of `Spawn`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_spawn_1(s: &Spawn, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("stack", &s.stack);
    d.field("rr", &s.rr);
    d.field("spawned", &s.spawned);
    d.field("image", &s.image);
    d.field("room", &s.room.is_some());
    d.field("exc_room", &s.exc_room.is_some());
}

/// The register image (GENERAL layout: x1 to x31, then pc) a new thread starts from: `sp` in x2, `tp` in x4, `arg` in a0 and `a1` in a1.
pub fn initial_general(entry: u64, sp: u64, arg: u64, tp: u64, a1: u64) -> [u64; 32] {
    let mut w = [0u64; 32];
    w[1] = sp;
    w[3] = tp;
    w[9] = arg;
    w[10] = a1;
    w[31] = entry;
    w
}

/// User threads alive in the whole system: the registry's own count (`UserState::register_thread` and `unregister_thread` are the only ways in and out, and
/// each keeps its process's `live_tids` in the same step), so a spawn or a start asks in O(1) however many processes there are (T335 F).
pub fn total_threads(us: &Shared) -> usize {
    us.parts.count()
}

/// What one more thread costs a job (slice T, T1, OD152): a thread slot, the frames of its kernel stack as kernel bytes that also take the
/// machine's commit (`Jobs::charge_frames`), and its records as kernel bytes (`THREAD_RECORD_BYTES`), billed to the job that owns the thread for
/// as long as it lives, and the thread's FP and vector register state with them (`kcore::job::thread_state_bytes`, T388). All or nothing (J1): `Exceeded` (QUOTA) for a limit of the job or an ancestor, `NoCommit` (NO_MEMORY) for the machine's. The
/// charge takes the [`Payer`] the THREAD policy admitted (T329) and asks the policy again first (`Denied`, ACCESS_DENIED, nothing charged), so a thread is
/// never charged to a job that denies threads.
pub fn charge_thread(jobs: &mut dyn JobsAt, payer: Payer) -> Result<(), JobError> {
    charge_thread_sized(jobs, payer, kcore::job::thread_state_bytes())
}

/// `charge_thread` with the register state's bytes named (the host's oracle for a non-zero state: the kernel's is `kcore::job::thread_state_bytes`).
pub fn charge_thread_sized(
    jobs: &mut dyn JobsAt,
    payer: Payer,
    state: u64,
) -> Result<(), JobError> {
    jobs.at(|jobs| {
        let job = payer.job();
        jobs.policy(job, payer.kinds())?;
        // (one charge of the three, the commit moved once: LGS2, `Jobs::charge_thread`)
        jobs.charge_thread(job, THREAD_RECORD_BYTES.saturating_add(state), KSTACK_PAGES)
    })
}

/// Give back what `charge_thread` took (J2: once, when the thread ends).
pub fn credit_thread(jobs: &mut dyn JobsAt, job: JobId) {
    credit_thread_sized(jobs, job, kcore::job::thread_state_bytes())
}

/// `credit_thread` for a thread charged with [`charge_thread_sized`].
pub fn credit_thread_sized(jobs: &mut dyn JobsAt, job: JobId, state: u64) {
    jobs.at(|jobs| jobs.credit_thread(job, THREAD_RECORD_BYTES.saturating_add(state), KSTACK_PAGES))
}

/// The base priority a new thread starts at (SCHED-SMP-SPEC 4.9): `want`, clamped to the job's `max_prio`. Every job's maximum is 1 to 63 (OD185:
/// `job_set_sched` refuses 0), so no clamp reaches 0, the idle thread's priority.
pub fn clamp_prio(jobs: &mut dyn JobsAt, job: JobId, want: u8) -> u8 {
    jobs.at(|jobs| {
        let max = jobs.sched(job).map_or(10, |s| s.max_prio);
        let p = want.min(max);
        debug_assert!(p != 0, "a user thread's priority is never 0");
        p
    })
}

/// `thread_spawn`'s record (`abi::spawn`), copied in from the caller's memory by [`thread_spawn_record`] before the target's space is locked.
#[derive(Clone, Copy, Debug)]
pub struct SpawnRecord([u64; 7]);

/// `process_start`'s record (`abi::start_record`) as the six arguments the rest of the call reads (`[process, entry, sp, bootstrap, arg, features]`), and
/// the target its handle named, copied in from the caller's memory by [`process_start_record`] before the target's space is locked.
#[derive(Clone, Copy, Debug)]
pub struct StartRecord {
    a: [u64; 6],
    tpid: u64,
}

impl StartRecord {
    /// The process the handle named (resolved in the same section as the record was read).
    pub fn target(&self) -> u64 {
        self.tpid
    }
}

/// `thread_spawn`'s first section (T335 section 3 (2)): the record at `a[1]` of `a[2]` bytes, read from the caller's memory (`spaces` holds the caller's
/// space alone); a bad pointer or size is the call's first error. Nothing changes.
#[inline(never)]
pub fn thread_spawn_record<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<SpawnRecord, Status> {
    let mut w = [0u64; 7];
    spawn_record(us, spaces, mem, me, (a[1], a[2]), &mut w)?;
    Ok(SpawnRecord(w))
}

/// `thread_spawn` whole, its two sections one after the other, each holding the space it needs: the record with the caller's, the rest with the target's
/// (the host tests; the kernel runs the sections itself, with its kernel stack made first).
pub fn thread_spawn_sections<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    creator_prio: u8,
    a: [u64; 6],
) -> Result<Spawn, Status> {
    let rec = {
        let mut own = crate::Spaces::one(&us.procs, me);
        thread_spawn_record(us, &mut own, mem, me, a)?
    };
    thread_spawn_target_section(us, mem, (me, creator_prio), a, &rec)
}

/// `thread_spawn_sections`'s second section, holding the target's space (a frame of its own: KT13).
#[inline(never)]
fn thread_spawn_target_section<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    a: [u64; 6],
    rec: &SpawnRecord,
) -> Result<Spawn, Status> {
    let mut target = match crate::spawn_target(&us.reg, &us.procs, me, a[0]) {
        Some(t) => crate::Spaces::one(&us.procs, t),
        None => crate::Spaces::none(),
    };
    thread_spawn(us, &mut target, mem, (me, creator_prio), a, rec)
}

/// Why a spawn's sections made no thread: a status, or tables built for a stack the call no longer asks for or that lost a table since (T372, NR9): the kernel's
/// rounds (`spawn_rounds`) build what is missing and ask again. Never a status, so that no refusal of the call can be taken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnErr {
    /// The tables the caller built are not the ones the call needs: nothing was made.
    Stale,
    /// The call's own refusal (a posted need is the kernel's remake, as for every call).
    Status(Status),
}

impl From<Status> for SpawnErr {
    fn from(s: Status) -> Self {
        SpawnErr::Status(s)
    }
}

impl SpawnErr {
    /// The status of the error, for the host entry `thread_spawn` (which plans no tables: with no plan nothing is stale, so a stale spawn there is the carrier with nothing to wait for, never reached).
    pub fn status(self) -> Status {
        match self {
            SpawnErr::Stale => crate::refuse(),
            SpawnErr::Status(s) => s,
        }
    }
}

/// `thread_spawn(process, args, size) -> handle, tid` (SYSCALLS.md, SCHED-SMP-SPEC 5.3) once its record `rec` is read ([`thread_spawn_record`]): create and
/// start a thread, with a stack the kernel maps in the process's stack arena (freed when the thread ends) unless the caller brings its own. `spaces` holds
/// the target's space (`crate::spawn_target`). `handle` is 0 for a detached thread. The caller spawns the kernel thread at `prio` and returns
/// the handle and the tid. It takes the target's `PROC` for the call; a caller that must hold it on over the spawn uses [`thread_spawn_locked`].
#[inline(never)]
pub fn thread_spawn<M: PhysMem>(
    us: &mut impl AsProcCx,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    a: [u64; 6],
    rec: &SpawnRecord,
) -> Result<Spawn, Status> {
    thread_spawn_pre(us, spaces, mem, (me, creator_prio), (a, 0), rec).map_err(SpawnErr::status)
}

/// [`thread_spawn`] with `pre`, what the caller built of the stack's tables (`spawn_pre`, or [`SPAWN_SLICED`], or 0: none; the host tests).
#[inline(never)]
pub fn thread_spawn_pre<M: PhysMem>(
    us: &mut impl AsProcCx,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    (a, pre): ([u64; 6], u128),
    rec: &SpawnRecord,
) -> Result<Spawn, SpawnErr> {
    let us = &mut us.proc_cx();
    let shared = us.shared;
    let target = spawn_target(shared, me, a[0])
        .ok()
        .and_then(|t| shared.procs.get(&t));
    let mut guard = target.map(|t| t.lock());
    let target = match (target, guard.as_deref_mut()) {
        (Some(t), Some(g)) => Some((t, g)),
        _ => None,
    };
    thread_spawn_locked(us, spaces, mem, (me, creator_prio), (&a, pre), rec, target)
}

/// [`thread_spawn`] under the target's `PROC` lock, which the caller holds over this and over the spawn and the registration that follow (OLF1: the state
/// is checked, and the thread joins its process, in one hold). `target` is the record the handle `a[0]` names and its guard (`None`: the handle names no
/// process, which the call's own checks say). Each step is a frame of its own (KT13).
#[inline(never)]
pub fn thread_spawn_locked<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    (a, pre): (&[u64; 6], u128),
    rec: &SpawnRecord,
    target: Option<(&Process, &mut ProcInner)>,
) -> Result<Spawn, SpawnErr> {
    spawn_checked(us, spaces, mem, (me, creator_prio, pre), (a, rec), target)
}

/// `thread_spawn_locked`'s checks, then the rest of the call. A frame of its own (KT13).
#[inline(never)]
fn spawn_checked<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio, pre): (u64, u8, u128),
    (a, rec): (&[u64; 6], &SpawnRecord),
    mut target: Option<(&Process, &mut ProcInner)>,
) -> Result<Spawn, SpawnErr> {
    let args = spawn_args(
        us,
        spaces,
        mem,
        (me, creator_prio),
        (a, rec),
        target.as_mut().map(|t| (t.0, &mut *t.1)),
    )?;
    let Some(target) = target else {
        return Err(Status::BadState.into());
    };
    spawn_rest(us, spaces, mem, (me, pre), &args, target)
}

/// `thread_spawn` after its checks; the unit of the thread backstop `spawn_args` took goes back with any refusal here (a refusal of `spawn_args` itself gave
/// it back already), in this frame and not a wrapper's: the undo of a refused spawn is on the deepest chain of the kernel's stacks. A frame of its own (KT13).
#[inline(never)]
fn spawn_rest<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, pre): (u64, u128),
    args: &SpawnArgs,
    (target, inner): (&Process, &mut ProcInner),
) -> Result<Spawn, SpawnErr> {
    // (the checks' space and section let go: the thread's object comes first, OSP4 part 2)
    mem.end();
    spaces.release();
    let r = match spawn_prepare(us, mem, me, args, inner) {
        Ok((image, made)) => spawn_tail(
            us,
            spaces,
            mem,
            (me, args, pre),
            made,
            image,
            (target, inner),
        ),
        Err(e) => Err(e.into()),
    };
    if r.is_err() {
        us.release_thread_slot();
    }
    r
}

/// `spawn_rest`'s admission, room, charge and object. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn spawn_prepare<M: PhysMem>(
    us: &mut ProcCx<'_>,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    args: &SpawnArgs,
    inner: &mut ProcInner,
) -> Result<(NewImage, Option<(Handle, ObjId)>), Status> {
    // (AC4: the process's job may forbid threads, to itself and below it: ACCESS_DENIED before anything is reserved, charged or made; the payer it gives is
    // what the thread's charges take, T329)
    let payer = mem
        .ledger()
        .at(|j| j.admit(args.tjob, abi::deny::THREAD))
        .map_err(crate::job_status)?;
    // (KT9: every allocation the registration needs is made here, before anything is charged or changed: the thread's record, its start, its
    // place in the process, and its register image)
    inner.reserve_thread()?;
    let image = new_thread_image(us)?;
    charge_thread(mem.ledger(), payer).map_err(crate::job_status)?;
    let made = spawn_object(us, mem.ledger(), (me, payer), args)?;
    Ok((image, made))
}

/// The room for the new thread's exceptions, when a channel covers its process (T257), then its stack (a VMO of its own that nobody holds a handle
/// to, mapped read-write, its table pages charged like any mapping's), then its registration. On a refusal what the call made goes back (the object,
/// the room). A frame of its own (KT13).
#[inline(never)]
fn spawn_tail<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, args, pre): (u64, &SpawnArgs, u128),
    made: Option<(Handle, ObjId)>,
    image: NewImage,
    (target, inner): (&Process, &mut ProcInner),
) -> Result<Spawn, SpawnErr> {
    let placed = spawn_stack_or_back(us, spaces, mem, (me, args, pre), made, (target, inner));
    if args.place.is_none() && matches!(placed, Err(SpawnErr::Stale)) {
        undo_stale_spawn(us, spaces, mem, (me, args.tjob), made);
    }
    spawn_finish(us, spaces, mem, args, (made, image, target), placed)
}

/// A stale refusal of a call that places no stack (`no_stack`'s, which undid nothing; a refused room or stack has undone its own): the handle to the
/// thread's object and the thread's charge go, after the sections have ended (OBJ comes first). A frame of its own (KT13).
#[inline(never)]
fn undo_stale_spawn<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, tjob): (u64, JobId),
    made: Option<(Handle, ObjId)>,
) {
    mem.end();
    spaces.release();
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    undo_spawn(made, &shared.procs, objs, mem.ledger(), (me, tjob));
}

/// `spawn_tail`'s last step: with the stack placed (a refusal is the answer), the sections end and the thread is registered. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn spawn_finish<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    args: &SpawnArgs,
    (made, image, target): (Option<(Handle, ObjId)>, NewImage, &Process),
    placed: Result<
        (
            Option<crate::SpawnStack>,
            Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
        ),
        SpawnErr,
    >,
) -> Result<Spawn, SpawnErr> {
    // (the stack's section and the target's space end before the registration takes the thread's object, or a refusal closes the handle to it: OBJ
    // comes first)
    let (stack, room) = placed?;
    mem.end();
    spaces.release();
    spawn_register(us, args, (made, stack), image, room, target)
}

/// `spawn_tail`'s room for the thread's exceptions, then its stack if the call places one; on a refusal the room goes back. A frame of its own
/// (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn spawn_stack_or_back<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, args, pre): (u64, &SpawnArgs, u128),
    made: Option<(Handle, ObjId)>,
    target: (&Process, &mut ProcInner),
) -> Result<
    (
        Option<crate::SpawnStack>,
        Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    ),
    SpawnErr,
> {
    let room = spawn_room_or_undo(us, mem.ledger(), (me, args), made)?;
    let Some(region) = args.place else {
        return no_stack(us, mem.ledger(), room, pre);
    };
    match spawn_stack(us, spaces, mem, (me, args, pre), region, made, target) {
        Ok(st) => Ok((Some(st), room)),
        Err(e) => {
            room_back(us, mem.ledger(), room);
            Err(e)
        }
    }
}

/// A call that places no stack (the caller's own): its room, unless tables were built for a stack the record no longer asks for (it was rewritten since the plan:
/// stale: the tables are the caller's to give back). A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn no_stack(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    pre: u128,
) -> Result<
    (
        Option<crate::SpawnStack>,
        Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    ),
    SpawnErr,
> {
    if pre != 0 && pre != SPAWN_SLICED {
        room_back(us, jobs, room);
        return Err(SpawnErr::Stale);
    }
    Ok((None, room))
}

/// `spawn_room` for `thread_spawn`, the object `made` for the thread undone on a refusal. A frame of its own (KT13).
#[inline(never)]
fn spawn_room_or_undo(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (me, args): (u64, &SpawnArgs),
    made: Option<(Handle, ObjId)>,
) -> Result<Option<kcore::fbox::FBox<crate::exception::ExcRoom>>, Status> {
    spawn_room(us, jobs, args.tpid, made.is_none()).inspect_err(|_| {
        let shared = us.shared;
        let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
        undo_spawn(made, &shared.procs, objs, jobs, (me, args.tjob));
    })
}

/// The room for the exceptions of a new thread of `pid` when an exception channel covers it (with a thread object to make if the thread will have
/// none), else `None`. QUOTA or NO_MEMORY with nothing changed. A frame of its own (KT13).
#[inline(never)]
fn spawn_room(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    pid: u64,
    with_object: bool,
) -> Result<Option<kcore::fbox::FBox<crate::exception::ExcRoom>>, Status> {
    // (the kernel's table must be held already: it is `HT`, which nothing takes under `PROC`; the caller takes it before the process's lock when a
    // channel covers the process. One that began to cover it since gets no room here, and its delivery makes it)
    if !crate::exception::covered(us, pid) || !us.ktable.held() {
        return Ok(None);
    }
    crate::exception::room_make(us, jobs, pid, with_object).map(Some)
}

/// Give back a room `spawn_room` made (the call failed after it).
fn room_back(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
) {
    if let Some(r) = room {
        crate::exception::room_release(
            &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut *us.sec),
            &us.shared.ktable,
            jobs,
            r,
        );
    }
}

/// A `thread_spawn` call, checked (`spawn_args`).
struct SpawnArgs {
    tpid: u64,
    tjob: JobId,
    entry: u64,
    arg: u64,
    tp: u64,
    flags: u32,
    caller_sp: u64,
    stack_len: u64,
    /// Where the kernel's stack goes (above its guard); `None`: the caller brings its own.
    place: Option<u64>,
    /// The guard the stack keeps clear below and above it (a page when the record says 0).
    guard_len: u64,
    prio: u8,
}

/// A new thread's register image and the room for its user part, both made before anything changes (KT9).
pub(crate) struct NewImage {
    regs: kcore::fbox::FBox<[u64; 32]>,
    room: kcore::fbox::Room<crate::part::UserPart>,
}

impl core::ops::Deref for NewImage {
    type Target = [u64; 32];
    fn deref(&self) -> &[u64; 32] {
        &self.regs
    }
}

impl core::ops::DerefMut for NewImage {
    fn deref_mut(&mut self) -> &mut [u64; 32] {
        &mut self.regs
    }
}

/// The image and the part's room (and every other room a thread's registration needs) for a new thread of process `pid`. NO_MEMORY with nothing changed.
#[inline(never)]
pub(crate) fn new_thread_image(us: &Shared) -> Result<NewImage, Status> {
    let regs = new_image()?;
    let room = us.reserve_part()?;
    Ok(NewImage { regs, room })
}

impl Spawn {
    /// Word `at` of the register image (0 once the image has been taken into the record).
    fn word(&self, at: usize) -> u64 {
        self.image
            .as_deref()
            .and_then(|w| w.get(at))
            .copied()
            .unwrap_or(0)
    }

    /// The start as the thread's record holds it: the registers as the image has them (`initial_general`), the rest from the fields.
    pub fn start(&self) -> ThreadStart {
        ThreadStart {
            pid: self.pid,
            entry: self.word(31),
            sp: self.word(1),
            arg: self.word(9),
            tp: self.word(3),
            spawned: self.spawned,
            a2: self.word(11),
        }
    }

    /// Build the thread's user part from what the spawner recorded (its process, object, round robin, register image and a SUSPENDED spawn's stop), in the
    /// room made before (allocating nothing). The kernel calls this **before** the spawn and hands the part to the record, so the record is in the table
    /// complete before the thread can run (P6); the host's registration (`thread_registered_by_spawner`) takes whatever is left. `None` once taken.
    #[inline(never)]
    pub fn take_part(&mut self) -> Option<kcore::fbox::FBox<crate::part::UserPart>> {
        let room = self.room.take()?;
        let start = self.start();
        let mut t = crate::part::UThread::new(self.obj, self.image.take());
        t.start = Some(start);
        if self.suspended {
            let mut s = Suspend::new();
            let _ = s.suspend(false);
            let _ = s.return_to_user();
            t.set_initial_suspend(s); // ([`UserPart::new`] sets `stop_owed` from it)
        }
        let (pid, flags, spawned) = (self.pid, u8::from(self.rr), self.spawned);
        Some(room.fill_with(move || crate::part::UserPart::new(pid, flags, spawned, t)))
    }
}

/// A new thread's register image, in its box (zeroed: `initial_general` fills it). NO_MEMORY without memory. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn new_image() -> Result<kcore::fbox::FBox<[u64; 32]>, Status> {
    let room = kcore::fbox::FBox::room().ok_or(Status::NoMemory)?;
    Ok(room.fill_with(|| [0u64; 32]))
}

/// Fill a new thread's register image (`initial_general`, with the system library's base in `a2`: AB7), in its box.
#[inline(never)]
pub(crate) fn fill_image(
    image: &mut [u64; 32],
    (entry, sp, arg, tp, a1): (u64, u64, u64, u64, u64),
    lib_base: u64,
) {
    *image = initial_general(entry, sp, arg, tp, a1);
    if let Some(w) = image.get_mut(11) {
        *w = lib_base; // (`a2`: AB7)
    }
}

/// The spawn record of `size` bytes at `ptr` (in the caller's memory; a versioned `(ptr, size)` record, AC3: `abi::spawn::ARGS_BYTES` is its first and only
/// version, so a shorter one is INVALID_ARGS and a longer one is NOT_SUPPORTED unless its tail is zero), as its seven words (into `w`). A bad pointer or size
/// is the call's first error.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: `read_versioned_in` returns exactly ARGS_BYTES (56) bytes, read at word indices below 7, so the slices are inside it and `try_into` of eight bytes cannot fail
#[inline(never)]
fn spawn_record<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    (ptr, size): (u64, u64),
    w: &mut [u64; 7],
) -> Result<(), Status> {
    const _: () = assert!(abi::spawn::ARGS_BYTES == 7 * 8);
    if !us.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    let raw = read_versioned_in(
        &mut spaces.of(me),
        mem,
        ptr,
        size,
        abi::spawn::ARGS_BYTES,
        abi::spawn::ARGS_BYTES,
    )?;
    for (i, x) in w.iter_mut().enumerate() {
        *x = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    }
    Ok(())
}

/// `thread_spawn_locked`'s `pre` for a caller that slices the tables of a large stack itself (the kernel): a stack of more than `TABLE_CHUNK_PAGES` pages is
/// never built here, the call says stale and the caller plans it. With 0 (the host tests) the call builds any stack in its one section.
pub const SPAWN_SLICED: u128 = u128::MAX;

/// What the section that maps a stack compares to know that the tables built for it are the ones it needs, one value that the caller made from its plan:
/// the stack's length in pages (bits 64 and up), its place in the arena (in pages, plus one, so that no place is 0: bits 32 to 63) and the `prune_gen` of the
/// space the tables were last known whole at (the low 32 bits); 0 means no tables were built before the section. The section needs the place and length to be the
/// same and no free of tables to have touched the stack's range since that generation (`AddressSpace::pruned_in`, T372).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a stack lies in the arena (`stack_place`), so the place is below 2^23 pages
pub fn spawn_pre(start: u64, pages: u64, gen: u32) -> u128 {
    (u128::from(pages) << 64)
        | (u128::from((start.wrapping_sub(abi::user::STACK_ARENA_BASE)) / 4096 + 1) << 32)
        | u128::from(gen)
}

/// The plan for building the page tables of a new thread's stack before the call's own sections (KLIM4 follow-up): `Some` when the stack the record asks for
/// has more than `TABLE_CHUNK_PAGES` pages, so that its tables are built a slice at a time with the locks let go between slices (`tables_step`) and the
/// call's section finds them there (`SpawnArgs::pre`). The call's own checks run (`spawn_args`) and nothing changes: an error, or a stack that is small, or
/// one the caller brings, is `None`, and the call itself says which. **The total work per call is the stack's own size**: `pages / TABLE_CHUNK_PAGES`
/// slices of at most 64 tables each, at most 256 for the arena's 32 GiB, and every table built is charged, so a job's limit ends it sooner.
#[inline(never)]
pub fn thread_spawn_plan<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    (a, rec): (&[u64; 6], &SpawnRecord),
    target: Option<(&Process, &mut ProcInner)>,
) -> Option<crate::TablePlan> {
    plan_checked(us, spaces, mem, (me, creator_prio), (a, rec), target)
}

/// `thread_spawn_plan` after its arguments. A frame of its own (KT13).
#[inline(never)]
fn plan_checked<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    (a, rec): (&[u64; 6], &SpawnRecord),
    target: Option<(&Process, &mut ProcInner)>,
) -> Option<crate::TablePlan> {
    let args = spawn_args(us.shared, spaces, mem, (me, creator_prio), (a, rec), target).ok()?;
    // (what `spawn_args` took for the thread goes back: the call that follows takes it again)
    us.release_thread_slot();
    plan_of(mem, &args)
}

/// The plan for the checked `args`: none for a job that denies threads (the call refuses it before anything is charged, so no tables are built for it), for a
/// stack the caller brings or for one of one slice. A frame of its own (KT13).
#[inline(never)]
fn plan_of<M: PhysMem>(mem: &mut dyn MemAccess<M>, args: &SpawnArgs) -> Option<crate::TablePlan> {
    mem.ledger()
        .at(|j| j.admit(args.tjob, abi::deny::THREAD))
        .ok()?;
    let start = args.place?;
    let pages = args.stack_len / 4096;
    (pages > crate::TABLE_CHUNK_PAGES).then_some(crate::TablePlan {
        tpid: args.tpid,
        job: args.tjob,
        start,
        pages,
        done: 0,
        placed: None,
        gen: 0,
        redo: 0,
        redo_at: 0,
        geo: None,
    })
}

/// `thread_spawn`'s checks: the record first (a bad pointer is the first error), then the handle, the priority, the target's state, the entry,
/// the sizes and the flags, the thread backstop, and the place of the stack. Nothing changes. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: stack_bytes and guard_bytes are checked against the stack arena's size (`stack_plan`) before any sum, so the sums are far below u64::MAX
#[inline(never)]
fn spawn_args<M: PhysMem>(
    us: &Shared,
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    (a, rec): (&[u64; 6], &SpawnRecord),
    target: Option<(&Process, &mut ProcInner)>,
) -> Result<SpawnArgs, Status> {
    let w = &rec.0;
    let prio_req = (w[5] & 0xffff_ffff) as u32;
    let flags = (w[5] >> 32) as u32;
    let tpid = spawn_target(us, me, a[0])?;
    let (tjob, (stack_len, guard_len), place) =
        spawn_checks(us, spaces, mem.ledger(), (tpid, target), w)?;
    let prio = if prio_req == 0 {
        clamp_prio(mem.ledger(), tjob, creator_prio)
    } else {
        prio_req as u8
    };
    Ok(SpawnArgs {
        tpid,
        tjob,
        entry: w[0],
        arg: w[1],
        tp: w[2],
        flags,
        caller_sp: w[6],
        stack_len,
        place,
        guard_len,
        prio,
    })
}

/// `spawn_args`'s checks against the target process `tpid` (`spawn_valid`), the thread backstop, and the stack's plan (`stack_plan`): the
/// target's job, the stack's length and its place.
#[inline(never)]
fn spawn_checks(
    us: &Shared,
    spaces: &crate::Spaces,
    jobs: &mut dyn JobsAt,
    (tpid, target): (u64, Option<(&Process, &mut ProcInner)>),
    w: &[u64; 7],
) -> Result<(JobId, StackLens, Option<u64>), Status> {
    let (target, inner) = target.ok_or(Status::BadState)?;
    // (OLF1: the record was found before its `PROC` was taken. A teardown marks `Dead` under `PROC` before it takes the record out, so a target that is
    // not `Dead` here keeps its space while the lock is held; a `Dead` one may have none left to look up)
    if target.state() == crate::ProcState::Dead {
        return Err(Status::BadState);
    }
    let space = spaces.get(tpid);
    jobs.at(|j| spawn_valid((target, space), j, w))?;
    if !us.reserve_thread_slot() {
        return Err(Status::NoMemory);
    }
    let own_stack = (w[5] >> 32) as u32 & abi::spawn::CALLER_STACK != 0;
    let (lens, place) = stack_plan((inner, space), own_stack, (w[3], w[4]))
        .inspect_err(|_| us.release_thread_slot())?;
    Ok((target.job, lens, place))
}

/// The process `thread_spawn`'s handle `h` names (THREADS).
#[inline(never)]
fn spawn_target(us: &Shared, me: u64, h: u64) -> Result<u64, Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let (_, tpid, _, _) =
        ipc::process_of(&us.reg, &caller.handles, Handle(h), ProcessRights::THREADS)?;
    Ok(tpid)
}

/// `spawn_args`'s checks of the record against the target (in the order of SYSCALLS.md): the priority (above the job's maximum it is refused,
/// ACCESS_DENIED, not clamped: the program asked for it), the target's state, then the entry, the sizes, the stack pointer and the flags.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: none: comparisons only
#[inline(never)]
fn spawn_valid(
    (target, space): (&crate::Process, &kcore::aspace::AddressSpace),
    jobs: &Jobs,
    w: &[u64; 7],
) -> Result<(), Status> {
    use abi::spawn as sp;
    let (entry, stack_bytes, guard_bytes) = (w[0], w[3], w[4]);
    let prio_req = (w[5] & 0xffff_ffff) as u32;
    let flags = (w[5] >> 32) as u32;
    let caller_sp = w[6];
    let max = jobs.sched(target.job).map_or(10, |j| j.max_prio);
    if (1..=63).contains(&prio_req) && prio_req as u8 > max {
        return Err(Status::AccessDenied);
    }
    if target.state() != crate::ProcState::Running
        || target.exit_code().is_some()
        || target.killed().is_some()
    {
        return Err(Status::BadState);
    }
    let own_stack = flags & sp::CALLER_STACK != 0;
    let entry_ok = space.region_perms_at(entry).is_some_and(|p| p.exec);
    let sp_ok = if own_stack {
        caller_sp.is_multiple_of(16) && (abi::user::BASE..=abi::user::TOP).contains(&caller_sp)
    } else {
        caller_sp == 0
    };
    // (with a caller stack the sizes mean nothing: asking for some is a mistake)
    let sizes_ok = !own_stack || (stack_bytes == 0 && guard_bytes == 0);
    if !entry_ok
        || !sizes_ok
        || !sp_ok
        || prio_req > 63
        || flags & !(sp::ROUND_ROBIN | sp::DETACHED | sp::CALLER_STACK | sp::SUSPENDED) != 0
        // (a suspended thread nobody holds a handle to could never be resumed)
        || (flags & sp::SUSPENDED != 0 && flags & sp::DETACHED != 0)
    {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// A new thread's stack length and guard length, in bytes.
type StackLens = (u64, u64);

/// The length of a new thread's stack and of its guard, and where the kernel puts the stack (`None`: the caller brings its own): a gap in the
/// arena for the guard and the stack, at or after the hint, wrapping once.
#[inline(never)]
fn stack_plan(
    target: (&ProcInner, &kcore::aspace::AddressSpace),
    own_stack: bool,
    (stack_bytes, guard_bytes): (u64, u64),
) -> Result<(StackLens, Option<u64>), Status> {
    use abi::spawn as sp;
    // (KLIM4, OD407 (4): a thread's stack has no maximum but the arena's: a length the arena cannot hold is the answer for "no gap", NO_MEMORY, checked before
    // any rounding or sum so that nothing can overflow; what a stack that fits costs is the quota's to refuse, QUOTA)
    let arena = abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE;
    if !own_stack && (stack_bytes > arena || guard_bytes > arena) {
        return Err(Status::NoMemory);
    }
    let stack_len = if stack_bytes == 0 {
        sp::DEFAULT_STACK
    } else {
        stack_bytes.next_multiple_of(4096)
    };
    let guard_len = if guard_bytes == 0 {
        4096
    } else {
        guard_bytes.next_multiple_of(4096)
    };
    if own_stack {
        return Ok(((stack_len, 0), None));
    }
    Ok((
        (stack_len, guard_len),
        Some(stack_place(target, stack_len, guard_len)?),
    ))
}

/// Where a new stack of `stack_len` bytes goes in `target`'s stack arena (above its guard of `guard_len`): a gap for the guard, the stack and
/// one more guard above it (the next stack up has a guard of its own below *its* start, so two stacks are never flush: a neighbour's overflow
/// always faults), at or after the hint, wrapping once. The gap must also leave every live stack's **own** guard clear, below and above it
/// (T83 (8)): only the stacks are mapped, so a gap search over the mappings alone would put a stack with a small guard inside a neighbour's
/// larger one, where that neighbour's overflow would run into it instead of faulting. NO_MEMORY: no gap.
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: the lengths are at most the arena's size each (`stack_plan`) and every live stack lies in the arena above its own guard, far below u64::MAX
#[inline(never)]
fn stack_place(
    (target, space): (&ProcInner, &kcore::aspace::AddressSpace),
    stack_len: u64,
    guard_len: u64,
) -> Result<u64, Status> {
    let (lo, hi) = (abi::user::STACK_ARENA_BASE, abi::user::STACK_ARENA_END);
    let total = guard_len + stack_len + guard_len;
    let mut from = target.stack_hint;
    let mut wrapped = false;
    loop {
        let Some(at) = space.find_gap(lo, hi, total, from) else {
            if wrapped {
                return Err(Status::NoMemory);
            }
            (wrapped, from) = (true, lo);
            continue;
        };
        let (start, end) = (at + guard_len, at + guard_len + stack_len);
        // the furthest end of the guarded spans this stack would sit in; the search goes on from where this stack would start past it (each
        // retry starts above the last candidate, so the walk ends). A retry happens only where guards of different sizes meet (equal guards
        // never put a candidate in a neighbour's: `find_gap` already keeps the candidate's own guard, as large, clear); its cost, a pass over
        // the process's live stacks, is the calling process's, bounded by its job's thread limit.
        match guarded_end_over(target, start, end) {
            None => return Ok(start),
            Some(past) => from = past.saturating_sub(guard_len).max(at + 4096),
        }
    }
}

/// The end of the furthest guarded span (`[region - guard, region + len + guard)`) of a live spawned stack of `target` that `[start, end)`
/// overlaps, or `None`.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `stack_place`: every live stack is in the arena above its own guard
fn guarded_end_over(target: &ProcInner, start: u64, end: u64) -> Option<u64> {
    target
        .stacks
        .values()
        .filter(|s| start < s.region + s.len + s.guard && s.region - s.guard < end)
        .map(|s| s.region + s.len + s.guard)
        .max()
}

/// `thread_spawn`'s thread object and the caller's handle to it (not for a detached thread: `None`). On `Err` the thread's charge is credited.
/// A frame of its own (KT13).
#[inline(never)]
fn spawn_object(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (me, payer): (u64, Payer),
    args: &SpawnArgs,
) -> Result<Option<(Handle, ObjId)>, Status> {
    if args.flags & abi::spawn::DETACHED != 0 {
        return Ok(None);
    }
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    let caller = shared.procs.get(&me).ok_or(Status::BadState)?;
    // (AC4: the thread's object is charged to the job the thread is, the target process's, not the caller's)
    match ipc::thread_object_create_in(
        objs,
        caller.handles.held_mut(),
        args.tpid,
        &mut Quota::new(jobs, payer),
    ) {
        Ok(x) => Ok(Some(x)),
        Err(e) => {
            credit_thread(jobs, args.tjob);
            Err(e)
        }
    }
}

/// `thread_spawn`'s stack at `region`: a VMO of its own (nobody holds a handle), mapped read-write; its table pages are charged like any
/// mapping's. On `Err` everything the call did is undone (the handle `made`, the thread's charge). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: the stack's length is at most the arena's size; the target process was looked up under the same lock
#[inline(never)]
fn spawn_stack<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, args, pre): (u64, &SpawnArgs, u128),
    region: u64,
    made: Option<(Handle, ObjId)>,
    (target, inner): (&Process, &mut ProcInner),
) -> Result<crate::SpawnStack, SpawnErr> {
    let (tpid, tjob, stack_len) = (args.tpid, args.tjob, args.stack_len);
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    match stack_map(
        ((target.job, inner), spaces.get_mut(tpid)),
        mem,
        (region, stack_len, pre),
    ) {
        Ok(vmo) => Ok(crate::SpawnStack {
            region,
            len: stack_len,
            guard: args.guard_len,
            vmo,
        }),
        Err(e) => {
            // (the stack's section and the target's space end before the handle to the thread's object goes: OBJ comes first)
            mem.end();
            spaces.release();
            undo_spawn(made, &shared.procs, objs, mem.ledger(), (me, tjob));
            Err(e)
        }
    }
}

/// Undo `thread_spawn`'s handle to the thread's object (if it made one) and the thread's charge.
#[inline(never)]
fn undo_spawn(
    made: Option<(Handle, ObjId)>,
    procs: &crate::ProcTable,
    objs: &mut kcore::ipc::Kobjs,
    jobs: &mut dyn JobsAt,
    (me, tjob): (u64, JobId),
) {
    if let Some((h, _)) = made {
        if let Some(c) = procs.get(&me) {
            let _ = c.handles.held_mut().close(objs, h);
        }
    }
    credit_thread(jobs, tjob);
}

/// `spawn_stack`'s VMO (room for it was reserved), mapped read-write at `region` in `t`, with the page-table charge's record (its room was
/// reserved too). On `Err` the VMO goes again. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the stack's length is at most the arena's size
#[inline(never)]
fn stack_map<M: PhysMem>(
    t: ((JobId, &mut ProcInner), &mut kcore::aspace::AddressSpace),
    mem: &mut dyn MemAccess<M>,
    (region, stack_len, pre): (u64, u64, u128),
) -> Result<kcore::aspace::VmoRef, SpawnErr> {
    // (a VMO of its own, so a family of its own, T305 B)
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    f.vmos.reserve_one()?;
    // (the stack is charged whole, now: a thread that has a stack never meets an exhausted machine touching it, OD192)
    let vmo = f
        .vmos
        .create_in(f.jobs, stack_len / 4096, t.0 .0, uid)
        .map_err(|e| match e {
            kcore::aspace::VmoError::Quota => Status::Quota,
            _ => Status::NoMemory,
        })?;
    stack_map_made(t, f, vmo, (region, stack_len, pre))
}

/// Whether the tables the caller built (`pre`, from `spawn_pre`) are not the ones the stack of `pages` pages at `region` needs: the place or the length
/// is not what was planned, or a free of tables touched the range since the plan was whole (a free elsewhere in the space does not count, T372).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the stack lies in the arena
fn spawn_stale(pre: u128, space: &kcore::aspace::AddressSpace, region: u64, pages: u64) -> bool {
    (pre >> 32) != (spawn_pre(region, pages, 0) >> 32)
        || space.pruned_in(pre as u32, region, region + pages * 4096) != Some(false)
}

/// `stack_map`'s VMO `vmo`, made, mapped at `region` with its region record and page tables charged; on `Err` the VMO goes again. A frame of its
/// own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the stack's length is at most the arena's size
#[inline(never)]
fn stack_map_made<M: PhysMem>(
    ((job, t), space): ((JobId, &mut ProcInner), &mut kcore::aspace::AddressSpace),
    f: kcore::vmofam::Sec<'_, M>,
    vmo: kcore::aspace::VmoRef,
    (region, stack_len, pre): (u64, u64, u128),
) -> Result<kcore::aspace::VmoRef, SpawnErr> {
    let perms = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    space.set_region_limit(f.jobs.ledger().region_limit(job));
    // (the stack's region record is charged, the region made, and only then its page tables built and charged, exactly: T297; nothing can fail after
    // a table is built, so none that was reachable is freed again and no hart has cached a walk through one, TLB2)
    let pages = stack_len / 4096;
    // (KLIM4 follow-up: a stack of more than `TABLE_CHUNK_PAGES` pages has its tables built before this section, a slice at a time, by the caller
    // (`thread_spawn_plan`); they are the ones this section needs only if they are whole (no table freed since) and the stack goes where they were built.
    // Otherwise nothing is made here and the caller builds them again: stale, which this section gives for no other reason)
    let stale = match pre {
        0 => false,
        SPAWN_SLICED => pages > crate::TABLE_CHUNK_PAGES,
        _ => spawn_stale(pre, space, region, pages),
    };
    if stale {
        let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
        return Err(SpawnErr::Stale);
    }
    let made = space.reserve_regions(f.jobs, 1).and_then(|()| {
        space
            .map_region(f.vmos, region, pages, vmo, 0, perms)
            .inspect_err(|_| space.settle_regions(f.jobs))
            .and_then(|()| {
                if pre != 0 && pre != SPAWN_SLICED {
                    return Ok(());
                }
                space
                    .reserve_tables(f.mm, f.jobs, job, region, pages)
                    .inspect_err(|_| {
                        let _ = space.unmap_region(f.mm, f.vmos, f.jobs, region);
                    })
            })
    });
    if let Err(e) = made {
        let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
        return Err(SpawnErr::Status(match e {
            kcore::aspace::RegionError::TooMany => Status::NoMemory,
            kcore::aspace::RegionError::Quota => Status::Quota,
            kcore::aspace::RegionError::Held => {
                // (`find_gap` places no stack in a range a REPLACE reserves, and the placement and the map are one hold, NR6)
                debug_assert!(false, "a stack placed in a range a REPLACE reserves");
                Status::InvalidArgs
            }
            _ => Status::InvalidArgs,
        }));
    }
    t.stack_hint = region + stack_len;
    Ok(vmo)
}

/// The end of `thread_spawn` (nothing can fail): its start registered (the thread joins its process's set when its spawner has the tid: `thread_registered_by_spawner`) (with the system library's base in
/// `a2`: AB7, every thread of a process starts with it so that code that starts at the program's entry finds it), a SUSPENDED thread's object
/// marked, and its register image filled.
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: the target process was looked up under the same lock; the start was registered just above
#[inline(never)]
fn spawn_register(
    us: &mut ProcCx<'_>,
    args: &SpawnArgs,
    (made, stack): (Option<(Handle, ObjId)>, Option<crate::SpawnStack>),
    mut image: NewImage,
    exc_room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    target: &Process,
) -> Result<Spawn, SpawnErr> {
    use abi::spawn as sp;
    let (tpid, flags) = (args.tpid, args.flags);
    let suspended = flags & sp::SUSPENDED != 0;
    spawn_start(us, args, made, stack, &mut image, target);
    Ok(Spawn {
        first: None,
        handle: made.map_or(0, |(h, _)| h.0),
        prio: args.prio,
        suspended,
        pid: tpid,
        obj: made.map(|(_, o)| o),
        stack,
        rr: flags & sp::ROUND_ROBIN != 0,
        spawned: true,
        image: Some(image.regs),
        room: Some(image.room),
        exc_room,
    })
}

/// `spawn_register`'s start: the register image of what the thread starts with (every thread of a process starts with the base in
/// `a2`, AB7, so that code that starts at the program's entry finds it), a SUSPENDED thread's object marked, and the register image filled. A frame of
/// its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the stack's region plus its length was mapped, so it is below the user limit
#[inline(never)]
fn spawn_start(
    us: &mut ProcCx<'_>,
    args: &SpawnArgs,
    made: Option<(Handle, ObjId)>,
    stack: Option<crate::SpawnStack>,
    image: &mut [u64; 32],
    target: &Process,
) {
    use abi::spawn as sp;
    let top = stack.map_or(args.caller_sp, |s| s.region + args.stack_len);
    let lib_base = target.libsys().base;
    if let (true, Some((_, o))) = (args.flags & sp::SUSPENDED != 0, made) {
        // (parked at the return to user mode, as `Spawn::take_part` records)
        let words = kcore::suspend::Words {
            suspended: true,
            at_user: true,
        };
        ipc::thread_set_stop(&mut us.objs(), o, words);
    }
    fill_image(image, (args.entry, top, args.arg, args.tp, 0), lib_base);
}

/// `process_start(process, args, size)` (SYSCALLS.md; the record is `abi::start_record`: `entry`, `sp`, `bootstrap`, `arg`, `features`): move the bootstrap channel end into a Created process as its handle 1 and register
/// its first thread (with NO_BOOTSTRAP, OD238: no channel moves and nothing is inserted). The caller spawns the kernel thread at `prio`. On any error nothing has changed. Each step is a frame of its own
/// (KT13).
/// `process_start`'s first section (T335 section 3 (2)): the process handle (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), then the record (a versioned
/// `(ptr, size)` record, AC3: it carries the bootstrap handle), read from the caller's memory (`spaces` holds the caller's space alone). Nothing changes.
#[inline(never)]
pub fn process_start_record<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<StartRecord, Status> {
    let tpid = start_process(us, me, a[0])?;
    let a = start_record(us, spaces, mem, me, (a[0], a[1], a[2]))?;
    Ok(StartRecord { a, tpid })
}

/// `process_start` whole, its two sections one after the other, each holding the space it needs: the handle and the record with the caller's, the rest
/// with the target's (the host tests; the kernel runs the sections itself, with its kernel stack made first).
#[cfg(feature = "host")]
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn process_start_sections<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    me: u64,
    a: [u64; 6],
) -> Result<Spawn, Status> {
    let rec = start_own_section(us, mem, me, a)?;
    if let Some(p) = us.shared.procs.get(&rec.target()) {
        process_start_reserve(p)?;
    }
    let mut spawn = start_target_section(us, mem, map, me, &rec)?;
    // (the commit the kernel makes under `PROC` in the hold that spawns the thread)
    let mut cx = us.proc_cx();
    if let Some(p) = cx.shared.procs.get(&spawn.pid) {
        let _g = p.lock();
        process_start_commit(&mut cx, mem.ledger(), (me, &rec), p, &mut spawn)?;
    }
    Ok(spawn)
}

#[cfg(feature = "host")]
/// `process_start_sections`'s first section, holding the caller's space (a frame of its own: KT13).
#[inline(never)]
fn start_own_section<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<StartRecord, Status> {
    let mut own = crate::Spaces::one(&us.procs, me);
    process_start_record(us, &mut own, mem, me, a)
}

#[cfg(feature = "host")]
/// `process_start_sections`'s second section, holding the target's space (a frame of its own: KT13).
#[inline(never)]
fn start_target_section<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    me: u64,
    rec: &StartRecord,
) -> Result<Spawn, Status> {
    let mut target = crate::Spaces::one(&us.procs, rec.target());
    process_start(us, &mut target, mem, map, me, rec)
}

/// `process_start` once its record `rec` is read ([`process_start_record`]); `spaces` holds the target's space. Everything else; the rest of the call
/// sees the arguments as the registers once held them, `[process, entry, sp, bootstrap, arg, features]`.
#[inline(never)]
pub fn process_start<M: PhysMem>(
    us: &mut impl AsProcCx,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    me: u64,
    rec: &StartRecord,
) -> Result<Spawn, Status> {
    let us = &mut us.proc_cx();
    let a = &rec.a;
    // (resolved again: a caller whose state changed between the sections finds out here)
    let tpid = start_process(us, me, a[0])?;
    if tpid != rec.tpid {
        return Err(Status::BadState);
    }
    start_target(us, me, a, tpid)?;
    let target = us.shared.procs.get(&tpid).ok_or(Status::BadState)?;
    // (`Created` to `Starting`, under the target's `HT`: one start has the process from here; every refusal below puts it back)
    if !target.aspace.life().start_begin() {
        return Err(Status::BadState);
    }
    if !us.reserve_thread_slot() {
        target.aspace.life().start_undo();
        return Err(Status::NoMemory);
    }
    start_checked(us, spaces, mem, map, tpid, a).inspect_err(|_| {
        us.release_thread_slot();
        target.aspace.life().start_undo();
    })
}

/// The room for a process's first thread in its sets (KT9: the start's commit and registration allocate nothing for them). Taken under the target's
/// `PROC`, so **before** its `AS` (the order is `HT < PROC < AS`): the caller of [`process_start`] makes this call first.
pub fn process_start_reserve(target: &Process) -> Result<(), Status> {
    target.lock().reserve_thread()
}

/// OLF4: is the room made for the start's first thread of another depth than what covers its process now: short (a channel installed since it was
/// made) or deep (an install counted then was refused)? Read under the target's `PROC`, in the hold that commits and registers: an install after that
/// hold finds the thread.
pub fn process_start_room_off(us: &Shared, spawn: &Spawn) -> bool {
    spawn.first.is_some() && crate::exception::room_off(us, spawn.pid, spawn.exc_room.as_deref())
}

/// The first thread's room made to fit what covers its process now (no `PROC` held; the caller holds the kernel's table): a deeper one gives its levels
/// back, a shallower one is let go and made again. QUOTA or NO_MEMORY with no room made: the caller then abandons the start
/// ([`process_start_abandoned`]).
pub fn process_start_room_fit(
    us: &mut impl AsProcCx,
    jobs: &mut dyn JobsAt,
    spawn: &mut Spawn,
) -> Result<(), Status> {
    let us = &mut us.proc_cx();
    if crate::exception::room_trim(us, jobs, spawn.pid, spawn.exc_room.as_deref_mut()) {
        return Ok(());
    }
    room_back(us, jobs, spawn.exc_room.take());
    spawn.exc_room = spawn_room(us, jobs, spawn.pid, true)?;
    Ok(())
}

/// The system library a start mapped, taken out of the target again: a start abandoned after [`process_start`] succeeded leaves nothing mapped. The
/// caller holds the target's space (`spaces`) and calls this before [`process_start_abandoned`], while the process is still `Starting`.
pub fn process_start_unmap<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    spawn: &Spawn,
) {
    let Some(job) = us.procs.get(&spawn.pid).map(|p| p.job) else {
        return;
    };
    if spawn.first.is_none() {
        return;
    }
    // (the base is the first thread's `a2`: AB7)
    let range = crate::LibRange {
        base: spawn.word(11),
        ..Default::default()
    };
    let span = map.span();
    map.unmap(spaces.get_mut(spawn.pid), mem, job, range, span);
    mem.end();
    spaces.release();
}

/// A start that fails before its commit, after [`process_start`] succeeded: what it charged is given back and the process is `Created` again (`Dead`, with
/// its teardown owed, if a kill landed meanwhile).
pub fn process_start_abandoned(us: &mut impl AsProcCx, jobs: &mut dyn JobsAt, spawn: &mut Spawn) {
    let us = &mut us.proc_cx();
    let shared = us.shared;
    if let Some(target) = shared.procs.get(&spawn.pid) {
        process_start_abandon(us, jobs, target, spawn);
        target.aspace.life().start_undo();
    }
}

/// The commit of a `process_start` (OLF1), under the target's `PROC` lock, which the caller holds over the spawn and the registration of the first thread
/// that follow: the entry, argument and library are written and the process is `Running`. A process killed while it was being started is `Dead`
/// instead: BAD_STATE, what the call made is given back, and the caller owes the teardown (the thread is not to be spawned).
#[inline(never)]
pub fn process_start_commit(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (me, rec): (u64, &StartRecord),
    target: &Process,
    spawn: &mut Spawn,
) -> Result<(), Status> {
    let Some((from, to)) = spawn.first else {
        return Ok(());
    };
    let base = spawn.word(11);
    let lib = crate::LibRange {
        base,
        text_start: base.saturating_add(u64::from(from)),
        text_end: base.saturating_add(u64::from(to)),
    };
    if target.aspace.life().start_commit() {
        // (only now, so that a start that lost to a kill leaves no entry, which is what says "never ran", and leaves the caller's handle with the
        // caller, SYSCALLS.md "on any error nothing changes". Whoever reads the entry or the library before the first thread runs holds `PROC`)
        target.set_start(spawn.word(31), spawn.word(9), lib);
        move_bootstrap(us, (me, target), &rec.a);
        return Ok(());
    }
    process_start_abandon(us, jobs, target, spawn);
    Err(Status::BadState)
}

/// Give back what a start made that will not spawn its thread: the thread's charge and backstop unit, and the room for its exceptions.
#[inline(never)]
fn process_start_abandon(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    target: &Process,
    spawn: &mut Spawn,
) {
    room_back(us, jobs, spawn.exc_room.take());
    credit_thread(jobs, target.job);
    us.release_thread_slot();
}

/// `process_start` once the handle, the record and the target are checked: the first thread's pieces, the charge and the rest. A frame of its own
/// (KT13).
#[inline(never)]
fn start_checked<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    tpid: u64,
    a: &[u64; 6],
) -> Result<Spawn, Status> {
    let (tjob, pieces) = start_pieces(us, spaces, mem, tpid, a)?;
    start_rest(us, spaces, mem, map, (tpid, tjob), a, pieces)
}

/// `start_checked`'s first half: the first thread's record, start and register image are made before anything changes (KT9), its charge is made, and the
/// room for its exceptions. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::type_complexity)] // (the pieces the rest of the call takes)
fn start_pieces<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    tpid: u64,
    a: &[u64; 6],
) -> Result<
    (
        JobId,
        (
            NewImage,
            Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
        ),
    ),
    Status,
> {
    // (the process's sets have room for their first thread since `process_create`)
    let image = new_thread_image(us)?;
    let tjob = start_entry(us, spaces, tpid, a)?;
    // (AC4: the process's job may forbid threads, and the first thread is one: ACCESS_DENIED, with the process still Created and the caller's handle with the caller)
    let payer = mem
        .ledger()
        .at(|j| j.admit(tjob, abi::deny::THREAD))
        .map_err(crate::job_status)?;
    // The thread's charge comes before anything changes: a refusal must leave the caller's handle with the caller and the process exactly as it
    // was (SYSCALLS.md: on any error nothing changes), or a retry would find handle 1 taken.
    charge_thread(mem.ledger(), payer).map_err(crate::job_status)?;
    // (the room for the first thread's exceptions, when a channel covers the process already: T257)
    let room = match spawn_room(us, mem.ledger(), tpid, true) {
        Ok(r) => r,
        Err(e) => {
            credit_thread(mem.ledger(), tjob);
            return Err(e);
        }
    };
    Ok((tjob, (image, room)))
}

/// `process_start` once the thread is charged: the library (`start_lib`) and the first thread's start.
#[inline(never)]
#[allow(clippy::too_many_arguments)] // (the call's state, its locks and its record: one frame, KT13)
fn start_rest<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    (tpid, tjob): (u64, JobId),
    a: &[u64; 6],
    (image, room): (
        NewImage,
        Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    ),
) -> Result<Spawn, Status> {
    // (on a refusal the room for the first thread's exceptions goes back: the steps undo their own work)
    let lib = match start_lib_section(us, spaces, mem, map, (tpid, tjob), a) {
        Ok(lib) => lib,
        Err(e) => {
            room_back(us, mem.ledger(), room);
            return Err(e);
        }
    };
    start_main_stack(us, spaces, tpid, a[2]);
    start_register(us, mem.ledger(), (tpid, tjob), a, (lib, image), room)
}

/// `start_rest`'s note of the main stack. A frame of its own (KT13).
#[inline(never)]
fn start_main_stack(us: &Shared, spaces: &mut crate::Spaces, tpid: u64, sp: u64) {
    // (T208: the region the first thread's stack pointer ends is the main stack; ANYWHERE keeps its gap from it, whichever arena the spawner put it in)
    if us.procs.contains_key(&tpid) {
        spaces.get_mut(tpid).note_main_stack(sp);
        // (and let go again: the registration takes the thread's object, and OBJ comes before AS, OSP4 part 2)
        spaces.release();
    }
}

/// `start_rest`'s library (`start_lib`), its section ended. A frame of its own (KT13).
#[inline(never)]
fn start_lib_section<M: PhysMem>(
    us: &mut ProcCx<'_>,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    (tpid, tjob): (u64, JobId),
    a: &[u64; 6],
) -> Result<crate::LibRange, Status> {
    let (lib, _span) = start_lib(
        us,
        spaces,
        mem,
        map,
        (tpid, tjob),
        a[5] & abi::start_features::NO_BOOTSTRAP != 0,
    )?;
    // (the library's section and the target's space end here: the commit moves the bootstrap handle, and OBJ comes first)
    mem.end();
    spaces.release();
    Ok(lib)
}

/// `process_start`'s process handle: a process with START (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED). The target. A frame of its own (KT13).
#[inline(never)]
fn start_process(us: &Shared, me: u64, h: u64) -> Result<u64, Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let (_, tpid, _, _) =
        ipc::process_of(&us.reg, &caller.handles, Handle(h), ProcessRights::START)?;
    Ok(tpid)
}

/// `process_start`'s record (AC3): `size` bytes at `ptr` (`abi::start_record::BYTES` is the first and only version), as the six arguments the rest of the call
/// reads: `[process, entry, sp, bootstrap, arg, features]`.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: `read_versioned_in` returns exactly `start_record::BYTES` (40) bytes, read at word indices below 5, so the slices are inside it and `try_into` of eight bytes cannot fail
#[inline(never)]
fn start_record<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    (process, ptr, size): (u64, u64, u64),
) -> Result<[u64; 6], Status> {
    const _: () = assert!(abi::start_record::BYTES == 5 * 8);
    if !us.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    let raw = read_versioned_in(
        &mut spaces.of(me),
        mem,
        ptr,
        size,
        abi::start_record::BYTES,
        abi::start_record::BYTES,
    )?;
    let w = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    Ok([process, w(0), w(1), w(2), w(3), w(4)])
}

/// `process_start`'s checks before anything is made, after the process handle and the record: the bootstrap channel (a channel with TRANSFER; with NO_BOOTSTRAP
/// there is none), the reserved `features` word (HD5: the named mechanisms are not there, NOT_SUPPORTED; anything else is not a feature, INVALID_ARGS), the
/// target's state (Created), and the thread backstop. A frame of its own (KT13).
#[inline(never)]
fn start_target(us: &Shared, me: u64, a: &[u64; 6], tpid: u64) -> Result<(), Status> {
    let features = a[5];
    // (NO_BOOTSTRAP, OD238: there is no bootstrap channel, so the argument names none and is looked at only after the features)
    let no_bootstrap = features & abi::start_features::NO_BOOTSTRAP != 0;
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    if !no_bootstrap {
        ipc::resolve(
            &us.reg,
            &caller.handles,
            Handle(a[3]),
            Some(abi::info::kind::CHANNEL),
            Rights::TRANSFER,
        )?;
    }
    if features & !abi::start_features::KNOWN != 0 {
        return Err(Status::InvalidArgs);
    }
    if features & abi::start_features::ALL != 0 {
        return Err(Status::NotSupported);
    }
    if no_bootstrap && a[3] != 0 {
        return Err(Status::InvalidArgs);
    }
    start_ready(us, tpid, no_bootstrap)
}

/// `process_start`'s target is Created and not ending, its handle table never held a handle unless the start has no bootstrap (the bootstrap channel
/// must become handle 1, and a table that `process_clone_handles` filled, or that has been through a slot, is not that table: BAD_STATE, T315; with
/// NO_BOOTSTRAP, OD238, nothing is inserted and the table is whatever it is), and the thread backstop has room.
#[inline(never)]
fn start_ready(us: &Shared, tpid: u64, no_bootstrap: bool) -> Result<(), Status> {
    let target = us.procs.get(&tpid).ok_or(Status::BadState)?;
    if target.state() != crate::ProcState::Created
        || target.exit_code().is_some()
        || target.killed().is_some()
        || (!no_bootstrap && target.handles.held_ref().slot_count() != 0)
        // (a clone under way, KLIM5: its table is half made, and no value in it is the bootstrap's)
        || target.handles.held_ref().is_cloning()
    {
        return Err(Status::BadState);
    }
    Ok(())
}

/// `process_start`'s entry (in an executable region of the target) and stack pointer (16-byte aligned, in the user range): the target's job.
#[inline(never)]
fn start_entry(
    us: &Shared,
    spaces: &crate::Spaces,
    tpid: u64,
    a: &[u64; 6],
) -> Result<JobId, Status> {
    let (entry, sp) = (a[1], a[2]);
    let target = us.procs.get(&tpid).ok_or(Status::BadState)?;
    let entry_ok = spaces
        .get(tpid)
        .region_perms_at(entry)
        .is_some_and(|p| p.exec);
    let sp_ok = sp.is_multiple_of(16) && (abi::user::BASE..=abi::user::TOP).contains(&sp);
    if !entry_ok || !sp_ok {
        return Err(Status::InvalidArgs);
    }
    Ok(target.job)
}

/// `process_start`'s room in the target's table (in memory: the handle is moved only when its arrival cannot fail); then the system library mapped
/// (AB7: now, while an error can still undo it), its page tables built and charged to the job exactly as `process_map`'s are (T297). On `Err` the thread's
/// charge is credited and the library unmapped. (The library and its span.) A frame of its own (KT13).
#[allow(clippy::expect_used)] // INVARIANT: the target was looked up under the same lock
#[inline(never)]
fn start_lib<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    map: &mut dyn crate::StartMap<M>,
    (tpid, tjob): (u64, JobId),
    no_bootstrap: bool,
) -> Result<(crate::LibRange, u64), Status> {
    let t = us.procs.get(&tpid).expect("target exists");
    // (no room for the bootstrap handle when there is none: OD238)
    if !no_bootstrap {
        if let Err(e) = t.handles.held_mut().reserve(1) {
            credit_thread(mem.ledger(), tjob);
            return Err(e);
        }
    }
    match map.map(spaces.get_mut(tpid), mem, tjob) {
        Ok(x) => Ok(x),
        Err(e) => {
            credit_thread(mem.ledger(), tjob);
            Err(e)
        }
    }
}

/// `process_start_commit`'s bootstrap channel end moved from the caller's table to the target's (with NO_BOOTSTRAP, OD238, nothing moves). A frame of its own
/// (KT13).
#[allow(clippy::expect_used)]
// INVARIANT: `start_target` found the handle a channel with TRANSFER, and the call has held the caller's `HT` since
#[inline(never)]
fn move_bootstrap(us: &mut ProcCx<'_>, (me, target): (u64, &crate::Process), a: &[u64; 6]) {
    if a[5] & abi::start_features::NO_BOOTSTRAP != 0 {
        return;
    }
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    let caller = shared.procs.get(&me).expect("caller exists");
    let moved = caller
        .handles
        .held_mut()
        .remove_for_transfer(objs, Handle(a[3]))
        .expect("the bootstrap handle was checked under this hold of the table");
    insert_bootstrap(target, objs, moved, shared.first_handle_gen);
}

/// The channel end `moved` arrives in the new process `target` as its handle 1 (a Created process's table is empty and its room was reserved).
#[allow(clippy::expect_used, clippy::panic)]
// INVARIANT: a `Created` process's table never held a handle and `start_lib` reserved its room, so the moved handle is handle 1
#[inline(never)]
fn insert_bootstrap(
    target: &crate::Process,
    objs: &mut kcore::ipc::Kobjs,
    moved: kcore::handle::Entry,
    first_gen: u64,
) {
    let first = target
        .handles
        .held_mut()
        .insert(objs, moved.obj, moved.rights)
        .expect("an empty table has room, and its memory was reserved");
    assert_eq!(
        first,
        abi::BOOTSTRAP_HANDLE,
        "the bootstrap channel must be handle 1"
    );
    // (AB3, test builds: the generations the later handles start at; the bootstrap handle above is value 1 by the ABI)
    target.handles.held_mut().set_first_generation(first_gen);
}

/// The end of `process_start`: the first thread's start (at the default priority, clamped to its job's maximum; the system library's base in
/// `a2`: AB7) and its register image.
#[inline(never)]
fn start_register(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (tpid, tjob): (u64, JobId),
    a: &[u64; 6],
    (lib, mut image): (crate::LibRange, NewImage),
    exc_room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
) -> Result<Spawn, Status> {
    let _ = us;
    let (entry, sp, arg) = (a[1], a[2], a[4]);
    let prio = clamp_prio(jobs, tjob, 10);
    fill_image(&mut image, (entry, sp, arg, 0, 0), lib.base);
    Ok(Spawn {
        first: Some((
            u32::try_from(lib.text_start.saturating_sub(lib.base)).unwrap_or(u32::MAX),
            u32::try_from(lib.text_end.saturating_sub(lib.base)).unwrap_or(u32::MAX),
        )),
        handle: 0,
        prio,
        suspended: false,
        pid: tpid,
        obj: None,
        stack: None,
        rr: false,
        spawned: false,
        image: Some(image.regs),
        room: Some(image.room),
        exc_room,
    })
}

// ---- EX1: thread_suspend, thread_resume, thread state ----

use kcore::suspend::{AtReturn, Resumed, Suspend, Words};

/// `thread_suspend(thread, flags)`'s flags word (SGN1): true for the `AT_USER` count. INVALID_ARGS for an undefined bit.
pub fn suspend_flags(flags: u64) -> Result<bool, Status> {
    if flags & !abi::suspend_flags::ALL != 0 {
        return Err(Status::InvalidArgs);
    }
    Ok(flags & abi::suspend_flags::AT_USER != 0)
}

/// `thread_suspend(thread, flags)`: MANAGE; a count goes up ([`part_suspend`]). Returns the thread and whether it was parked: if not, the caller makes it
/// reach its stop point (a reschedule interrupt for one running user code; a wake by id for one blocked in a call, but never for `AT_USER`, which a
/// sleeper does not see until it returns).
pub fn thread_suspend(
    us: &mut UserState,
    me: u64,
    current: kcore::sched::Tid,
    h: u64,
    flags: u64,
) -> Result<(kcore::sched::Tid, bool), Status> {
    let (tid, pid) =
        crate::thread_target(&us.reg, &us.procs, us.parts, me, current, h, Rights::MANAGE)?;
    let at_user = suspend_flags(flags)?;
    let parts = us.parts;
    let objs = &mut us.objs();
    let parked = part_suspend(parts, tid, pid, at_user, &mut |o, words| {
        ipc::thread_set_stop(objs, o, words)
    })?;
    Ok((tid, parked))
}

/// `thread_suspend`'s change of the target's own part, under its `THREAD` lock (so the kernel's lock-free call makes it too): the named stop count goes up,
/// and a **parked** target is stopped already, so `set(object, words)` raises what is not up **inside the same hold** (`THREAD` before the thread's own
/// `OBJ`: legal), and the words and the state change as one against a racing resume or the thread's own stop (INVARIANTS: SUSPENDED is up only while the
/// thread is parked or stopped in `suspend_blocks`). A target that is not parked is not raised for: it raises its signals itself. Whether it was parked.
pub fn part_suspend(
    dir: &dyn PartDir,
    tid: kcore::sched::Tid,
    pid: u64,
    at_user: bool,
    set: &mut dyn FnMut(ObjId, Words),
) -> Result<bool, Status> {
    let r = crate::part::with_thread(dir, tid, |t| {
        if t.part().pid() != pid {
            return Err(Status::BadState);
        }
        let obj = t.obj.ok_or(Status::BadState)?;
        let parked = t.parked;
        let entry = t.suspend_entry();
        if !entry.suspend(at_user) {
            return Err(Status::NoMemory);
        }
        if parked {
            // asleep in the park at the return to user mode (a stopped process, or a thread that was resumed and has not run yet to leave it): it has
            // stopped, and the signals rise now if they were not up
            if entry.return_to_user() == (AtReturn::Park { raise: true }) {
                set(obj, entry.words());
            }
        }
        Ok(parked)
    });
    r.ok_or(Status::BadState)?
}

/// `thread_resume(thread, flags)`: MANAGE; the named count goes down; a stop that ends drops its signals. Returns the thread and whether a stopped thread
/// is to be woken. BAD_STATE when that count is 0.
pub fn thread_resume(
    us: &mut UserState,
    me: u64,
    current: kcore::sched::Tid,
    h: u64,
    flags: u64,
) -> Result<(kcore::sched::Tid, bool), Status> {
    let (tid, pid) =
        crate::thread_target(&us.reg, &us.procs, us.parts, me, current, h, Rights::MANAGE)?;
    let at_user = suspend_flags(flags)?;
    let parts = us.parts;
    let objs = &mut us.objs();
    let r = part_resume(parts, tid, pid, at_user, &mut |o, words| {
        ipc::thread_set_stop(objs, o, words)
    })?;
    match r {
        Resumed::Still => Ok((tid, false)),
        Resumed::Running { wake, .. } => Ok((tid, wake)),
    }
}

/// `thread_resume`'s change of the target's own part, under its `THREAD` lock and nothing else: the count goes down, and the suspend state goes when
/// nothing holds the thread. What the resume came to; signals that fall do so through `set(object, words)` inside the same hold (as `part_suspend`), and
/// the caller wakes a stopped thread after.
pub fn part_resume(
    dir: &dyn PartDir,
    tid: kcore::sched::Tid,
    pid: u64,
    at_user: bool,
    set: &mut dyn FnMut(ObjId, Words),
) -> Result<Resumed, Status> {
    let r = crate::part::with_thread(dir, tid, |t| {
        if t.part().pid() != pid {
            return Err(Status::BadState);
        }
        let obj = t.obj.ok_or(Status::BadState)?;
        let s = t.suspend_mut().ok_or(Status::BadState)?;
        let r = s.resume(at_user).ok_or(Status::BadState)?;
        let (words, active) = (s.words(), s.active());
        if let Resumed::Running { clear, .. } = r {
            if !active {
                t.suspend_remove();
            }
            if clear {
                set(obj, words);
            }
        }
        Ok(r)
    });
    r.ok_or(Status::BadState)?
}

/// `thread_self()` (SGN1): a handle to the calling thread `tid` with [`Rights::THREAD_SELF`], in its process `me`'s table (`handles`, whose `HT` the
/// caller holds). The thread's object if it has a living one (a signal and every handle name the same one); else one made now and charged to the
/// process's `job` (a process's first thread and a detached one have none).
pub fn thread_self(
    parts: &dyn PartDir,
    objs: &mut ipc::Kobjs,
    handles: &klock::htcell::HtCell,
    jobs: &mut dyn JobsAt,
    (me, job): (u64, JobId),
    tid: kcore::sched::Tid,
) -> Result<u64, Status> {
    if handles.held_ref().room() < 1 {
        return Err(Status::Quota);
    }
    if handles.held_mut().reserve(1).is_err() {
        return Err(Status::NoMemory);
    }
    let have = crate::part::with_thread(parts, tid, |t| t.obj)
        .ok_or(Status::BadState)?
        .filter(|&o| objs.retain(o));
    if let Some(o) = have {
        return own_handle(objs, handles, o);
    }
    make_own(parts, objs, handles, jobs, (me, job), tid)
}

/// [`thread_self`] for a thread with no object: make it (a frame of its own: KT13).
#[inline(never)]
fn make_own(
    parts: &dyn PartDir,
    objs: &mut ipc::Kobjs,
    handles: &klock::htcell::HtCell,
    jobs: &mut dyn JobsAt,
    (me, job): (u64, JobId),
    tid: kcore::sched::Tid,
) -> Result<u64, Status> {
    let (h, o) = ipc::thread_object_create_in(
        objs,
        handles.held_mut(),
        me,
        &mut Quota::new(jobs, Payer::unpoliced(job)),
    )?;
    ipc::thread_set_tid(objs, o, tid);
    // (another maker, an exception room's on another thread, may have given the thread its object since the look: one object per thread. The reference
    // to theirs is taken in the same hold that finds it, `THREAD` before `OBJ`: its room may be given back the moment the lock is let go)
    let winner = crate::part::with_thread(parts, tid, |t| {
        if let Some(w) = t.obj.filter(|&w| objs.retain(w)) {
            return Some(w);
        }
        t.obj = Some(o);
        None
    });
    match winner {
        Some(None) => match handles.held_mut().replace(objs, h, Rights::THREAD_SELF) {
            Ok(h) => Ok(h.0),
            Err(e) => {
                let _ = handles.held_mut().close(objs, h);
                Err(e)
            }
        },
        Some(Some(w)) => {
            let _ = handles.held_mut().close(objs, h);
            if handles.held_mut().reserve(1).is_err() {
                objs.release(w);
                return Err(Status::NoMemory);
            }
            own_handle(objs, handles, w)
        }
        None => {
            let _ = handles.held_mut().close(objs, h);
            Err(Status::BadState)
        }
    }
}

/// A `thread_self` handle to the object `o`, whose reference the caller has taken (given back on failure).
fn own_handle(
    objs: &mut ipc::Kobjs,
    handles: &klock::htcell::HtCell,
    o: ObjId,
) -> Result<u64, Status> {
    match handles.held_mut().insert(objs, o, Rights::THREAD_SELF) {
        Ok(h) => Ok(h.0),
        Err(e) => {
            objs.release(o);
            Err(e)
        }
    }
}

/// The thread is at the head of a wait's loop with a stop pending: it stops there, and SUSPENDED rises (the host tests' side of `suspend_blocks`).
pub fn thread_blocks(us: &mut UserState, pid: u64, tid: kcore::sched::Tid) -> bool {
    let parts = us.parts;
    let objs = &mut us.objs();
    crate::part::with_thread(parts, tid, |t| {
        let raise = t.suspend_mut()?.blocks();
        if raise {
            let words = t.suspend().map(|s| s.words()).unwrap_or_default();
            if let Some(obj) = t.obj.filter(|_| t.part().pid() == pid) {
                ipc::thread_set_stop(objs, obj, words);
            }
        }
        Some(raise)
    })
    .flatten()
    .unwrap_or(false)
}

/// Is the thread suspended (a count is above 0, or it has an exception pending)?
pub fn thread_is_suspended(us: &UserState, tid: kcore::sched::Tid) -> bool {
    us.with_suspend(tid, |s| s.active()).unwrap_or(false)
}

/// Is the thread suspended with SUSPENDED not up (a resume and a new suspend came before the woken thread ran)? A parked thread that finds this
/// leaves its sleep and parks again, which raises the signal.
pub fn thread_stop_pending(us: &UserState, tid: kcore::sched::Tid) -> bool {
    us.with_suspend(tid, |s| s.park_pending()).unwrap_or(false)
}

/// A thread that was parked leaves the return to user mode (woken with a count of 0, or killed).
pub fn thread_unparked(us: &mut UserState, tid: kcore::sched::Tid) {
    us.with_suspend(tid, |s| s.unparked());
}

/// What `thread_read_state` and `thread_write_state` may act on: the thread (MANAGE) that has stopped: suspended and parked at the return to
/// user mode, or (for a read) stopped inside a blocking call. BAD_STATE otherwise, and for a write while the thread is inside its call.
pub fn thread_state_target(
    us: &crate::Shared,
    me: u64,
    current: kcore::sched::Tid,
    h: u64,
    write: bool,
) -> Result<(kcore::sched::Tid, u64), Status> {
    if h == 0 {
        // (a thread cannot read its own registers: it is running)
        return Err(Status::BadState);
    }
    let (tid, pid) =
        crate::thread_target(&us.reg, &us.procs, us.parts, me, current, h, Rights::MANAGE)?;
    let ok = us
        .with_suspend(tid, |s| s.stopped() && !(write && !s.parked()))
        .ok_or(Status::BadState)?;
    if !ok {
        return Err(Status::BadState);
    }
    Ok((tid, pid))
}

/// A thread that ends takes its record, and with it its suspend state, its register images and its flags.
#[inline(never)]
pub fn thread_suspend_forget(us: &mut UserState, jobs: &mut dyn JobsAt, tid: kcore::sched::Tid) {
    us.unregister_thread(tid, jobs);
}

/// The spawner's registration of a new thread, once it has the tid (EX1, KT9): it joins its process with the room made before, so the
/// thread is known to `thread_suspend`, kill and the rest from the moment the call returns and nothing here can fail. A SUSPENDED thread is
/// stopped, with its register image, before the handle that can resume it is handed back (it has not run: it is where a thread parked at the
/// return to user mode is). Takes the process's `PROC`; a spawner that holds it already uses [`thread_registered_locked`].
#[inline(never)]
pub fn thread_registered_by_spawner(
    us: &mut impl AsProcCx,
    tid: kcore::sched::Tid,
    sp: &mut Spawn,
) {
    let us = &mut us.proc_cx();
    let shared = us.shared;
    match shared.procs.get(&sp.pid) {
        Some(p) => {
            let mut g = p.lock();
            thread_registered_locked(us, tid, sp, Some((p, &mut g)));
        }
        None => thread_registered_locked(us, tid, sp, None),
    }
}

/// [`thread_registered_by_spawner`] with the process's `PROC` held by the caller (`None`: the process is out of the table).
#[inline(never)]
pub fn thread_registered_locked(
    us: &mut ProcCx<'_>,
    tid: kcore::sched::Tid,
    sp: &mut Spawn,
    process: Option<(&Process, &mut ProcInner)>,
) {
    // (the kernel handed the part to the record at the spawn, `Spawn::take_part`; the host's directory takes it here)
    let part = sp.take_part();
    us.adopt_thread(tid, part);
    if let Some((p, g)) = process {
        p.thread_joins(g, tid, sp.stack);
    }
    // (the room for its exceptions, with the kernel's handle to its object, or an object made now: T257)
    if let Some(room) = sp.exc_room.take() {
        // (a thread that has not run has no room of its own yet: nothing comes back)
        let spare = crate::exception::room_install(us, tid, room, sp.obj);
        debug_assert!(spare.is_none(), "a new thread had a room");
    }
    if let Some(o) = sp.obj {
        ipc::thread_set_tid(&mut us.objs(), o, tid);
        if sp.suspended {
            // (inside the thread's own hold and only while it is still stopped: a sibling that already resumed it through the handle has lowered the word, and a
            // late raise would leave SUSPENDED up on a running thread)
            let parts = us.parts;
            let objs = &mut us.objs();
            crate::part::with_thread(parts, tid, |t| {
                if let Some(s) = t.suspend().filter(|s| s.active()) {
                    ipc::thread_set_stop(objs, o, s.words());
                }
            });
        }
    }
}

/// [`thread_spawn_plan`] as `thread_spawn` takes its locks (the host tests): the target's `PROC` for the call, the space `spaces` holds.
#[inline(never)]
pub fn thread_spawn_planned<M: PhysMem>(
    us: &mut impl AsProcCx,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (me, creator_prio): (u64, u8),
    a: [u64; 6],
    rec: &SpawnRecord,
) -> Option<crate::TablePlan> {
    let us = &mut us.proc_cx();
    let shared = us.shared;
    let target = spawn_target(shared, me, a[0])
        .ok()
        .and_then(|t| shared.procs.get(&t))?;
    let mut guard = target.lock();
    thread_spawn_plan(
        us,
        spaces,
        mem,
        (me, creator_prio),
        (&a, rec),
        Some((target, &mut guard)),
    )
}
