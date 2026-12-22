//! The read request's calls and steps (AVR2, OD416, KERNEL-V1-SPEC's second amendment of 2026-12-16, INVARIANTS AR1): `vmo_read_async` makes the request and its first step runs
//! in the creating call, after its section; every later step is run by the thread that ended the request's wait (`pager::wake_ended` hands the enders' requests to
//! `Env::step_requests`), with no lock held; `vmo_read_result` copies the bytes out; closing the handle is the cancel (`close`). The record, the state word and the hand-over
//! are `kcore::aread`'s: this is what is done under them.
//!
//! **A step** reads the bytes from the cursor in sections of the VMO's family (`Vmos::read_step`, sliced as `vmo_read` is), straight from the frames into
//! the request's buffer (`kcore::aread::ReqDest`: a word at a time, no staging copy, so the step needs no stack chunk and takes one section per `STEP_BYTES`, not one per 512 bytes). A page that is not there is waited for as a thread waits: the request registers with the pager the need names (the client's, or the swap area's for a
//! page out on swap) in **the hold of that pager's `OBJ` that looked at the page** (`pager::pager_wait_begin`: the word moves `STEPPING -> REGISTERED` there), is flushed, and
//! the step ends: **nothing of the record is touched after the registration**, an ender owns it (AR1). A page a mapping walk holds off (`Fenced`) is waited for in the thread that
//! runs the step, as `vmo_read` waits (`Env::fence_wait`: lending priority, OD284). Every outcome of the read is the request's (item 8 of the amendment): OK, the status the pager
//! failed the page with, PEER_CLOSED (the pager died, or no pager can supply the page), BAD_HANDLE (the VMO went), INVALID_ARGS (the VMO shrank below the range), NO_MEMORY
//! (a read of a swap page that finds no frame with nothing in flight and nothing to write out, S5).
//!
//! No lock is held between two sections of a step, nothing waits, nothing is polled: the request waits as a node of its pager's index and is stepped by the event that ends the wait.

use crate::pager::{pager_flush_as, pager_wait_begin, Begin, Env, Finder};
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use kcore::aread::{stats, ReadReq};
use kcore::aspace::{PagerNeed, ReadAt, VmoError};
use kcore::ipc::{self, Kobjs, Quota};
use kcore::job::{JobId, Resource};
use kcore::object::ObjId;
use kcore::pager::Outcome;
use kcore::pagetable::PhysMem;
use kcore::sched::Tid;
use kcore::vmofam::MemAccess;
use klock::waitlist::{free_req, req_at};

/// What `vmo_read_async` made: the handle, the request's object and its record's address (the first step's name for it).
#[derive(Debug, Clone, Copy)]
pub struct Created {
    pub handle: Handle,
    pub obj: ObjId,
    pub addr: usize,
}

/// `vmo_read_async(vmo, offset, length, job) -> request`: the checks in the order of SYSCALLS.md (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for READ on the VMO; then the job: BAD_HANDLE,
/// WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation policy that denies read requests; INVALID_ARGS for a length of 0 or a range outside the VMO; TOO_BIG; NOT_SUPPORTED for a device
/// VMO; QUOTA; NO_MEMORY), then the record, its charge and the object and its handle. **Nothing is made on an error.** `who` is the calling thread and its effective priority (what a
/// swap area's starved mark carries). The caller runs the first step (`first_step`) after its section ends.
#[inline(never)]
pub fn create_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    who: (Tid, u8),
    a: &[u64; 6],
) -> Result<Created, Status> {
    let (id, payer, offset, length, (viewed, file)) = admit_in(objs, (handles, job), mem, a)?;
    // (STR7: a request made from a File that `file_create` made is counted in the file's `outside` from here, in a section of its own, until its object's destruction (`kernel::user::wake`); undone if it is not made)
    let counted = viewed && count_view(mem, id);
    let made = make_in(
        objs,
        handles,
        mem,
        (id, offset, length),
        (payer, who, (counted, file)),
    );
    if made.is_err() && counted {
        let f = mem.fam(id);
        f.vmos.file_out_drop(id.id, kcore::aspace::Hold::NONE);
        mem.end();
    }
    made
}

/// Count one holder outside the file's maker (a read request made from a view), in a section of the VMO's family that ends here; false for a VMO that has no content size. A frame of its own (KT13).
#[inline(never)]
fn count_view<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: kcore::aspace::VmoRef) -> bool {
    let counted = mem
        .fam(id)
        .vmos
        .file_out_add(id.id, kcore::aspace::Hold::NONE);
    mem.end();
    counted
}

/// The size in pages and the kind of the VMO, read in a section of its family that ends here (the family's section ends before an object is made: `OBJ` comes before `VMO`). A frame
/// of its own (KT13).
#[inline(never)]
fn size_of_vmo<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: kcore::aspace::VmoRef,
) -> (Option<u64>, Option<kcore::aspace::VmoKind>) {
    let r = {
        let f = mem.fam(id);
        (f.vmos.pages(id.id), f.vmos.kind(id.id))
    };
    mem.end();
    r
}

/// [`admit_in`]'s first step: the VMO or File the request reads, and whether the handle was a counted File and any File. A frame of its own (KT13).
#[inline(never)]
fn admit_handle(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    h: u64,
) -> Result<(kcore::aspace::VmoRef, (bool, bool)), Status> {
    let held = ipc::vmo_or_file_of(objs.registry_for_call(), handles, Handle(h), Rights::READ)?;
    Ok((held.vmo, (held.counted(), held.file)))
}

/// What [`admit_in`] settles: the VMO, the payer, the range and whether the handle was a counted File and any File.
type Admitted = (
    kcore::aspace::VmoRef,
    kcore::job::Payer,
    u64,
    usize,
    (bool, bool),
);

/// The checks of [`create_in`], in the order of SYSCALLS.md: the VMO and the job's handles, the policy, the range and the length. A frame of its own (KT13).
#[inline(never)]
fn admit_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<Admitted, Status> {
    // (STR20: a VMO or a File)
    let (id, sides) = admit_handle(objs, handles, a[0])?;
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[3], abi::deny::READ_REQUEST),
    )?;
    let (offset, length) = (a[1], a[2]);
    let (pages, kind) = size_of_vmo(mem, id);
    let size = pages.ok_or(Status::BadHandle)?.saturating_mul(4096);
    if length == 0 || offset.checked_add(length).is_none_or(|end| end > size) {
        return Err(Status::InvalidArgs);
    }
    if length > abi::limits::MAX_MSG_BYTES as u64 {
        return Err(Status::TooBig);
    }
    if kind == Some(kcore::aspace::VmoKind::Device) {
        return Err(Status::NotSupported);
    }
    Ok((id, payer, offset, length as usize, sides))
}

/// The end of [`create_in`], after every check: the charge's quota, then the record, the cell, the object and its handle, and the object's name in the record. A frame of its own (KT13).
#[inline(never)]
fn make_in<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    args: (kcore::aspace::VmoRef, u64, usize),
    (payer, who, view): (kcore::job::Payer, (Tid, u8), (bool, bool)),
) -> Result<Created, Status> {
    let job = payer.job();
    let mut q = Quota::new(mem.ledger(), payer);
    let (handle, obj, addr) = make_seeded(objs, handles, &mut q, args, (job, who, view))?;
    req_at(addr).set_obj(obj);
    Ok(Created { handle, obj, addr })
}

/// The record's material and the object made from it. A frame of its own (KT13).
#[inline(never)]
fn make_seeded(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    q: &mut Quota,
    args: (kcore::aspace::VmoRef, u64, usize),
    (job, who, view): (JobId, (Tid, u8), (bool, bool)),
) -> Result<(Handle, ObjId, usize), Status> {
    let seed = seed_of(args, (job, who), view)?;
    ipc::read_request_create_in(objs, handles.held_mut(), q, seed)
}

/// The material of a record: the charge's amounts (the buffer's rounded to the allocator's class); the buffer itself is made by the creation after the charge (QUOTA before NO_MEMORY). A frame of its own (KT13).
#[inline(never)]
fn seed_of(
    (id, offset, length): (kcore::aspace::VmoRef, u64, usize),
    (job, who): (JobId, (Tid, u8)),
    (view, file): (bool, bool),
) -> Result<kcore::aread::Seed, Status> {
    Ok(kcore::aread::Seed {
        vmo: id,
        offset,
        job,
        kbytes: kcore::aread::record_bytes(),
        ibytes: kcore::aread::buffer_bytes(length),
        tid: who.0,
        prio: who.1,
        length,
        view,
        file,
    })
}

/// The creating call's first step, with no lock held (after its section): the request is STEPPING and its creator's.
pub fn first_step<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    addr: usize,
    in_call: bool,
) {
    let prio = req_at(addr).node.prio();
    step(env, mem, addr, Finder::Waiter { prio, in_call });
}

/// The steps of the requests an ender unlinked (`Env::step_requests`): each in its turn, with no lock held, and a preemption point after each batch's last.
pub fn step_ended<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    reqs: &[usize],
) {
    for &addr in reqs {
        step(env, mem, addr, Finder::Flush);
    }
}

/// What a read from the cursor met.
enum Got {
    /// Every byte is in the buffer.
    Done,
    /// A page that is not there: the pager's need, or the fence's.
    Need(PagerNeed),
    /// The read ends with this status.
    Failed(Status),
}

/// One step of request `addr`, **owned by the caller** (its word says STEPPING: the creator's first step, or an ender's), with no lock held: read, then finish or register. `finder` is
/// who runs the step (the creating call's: its own swap-out pass at its priority; an ender's: the memory worker's unit). A frame of its own (KT13).
#[inline(never)]
pub fn step<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    addr: usize,
    finder: Finder,
) {
    stats::STEPS.fetch_add(1, Ordering::Relaxed);
    let rq = req_at(addr);
    // (the swap count of the wait this step ends: the call that takes a slot away asks whether any waits, `kcore::swap::waiting`)
    if rq.set_counted(false) {
        kcore::swap::waiting_leave();
    }
    loop {
        if rq.word().is_closed() {
            stats::FREED_BY_STEPPER.fetch_add(1, Ordering::Relaxed);
            free(env, addr);
            return;
        }
        // (the wait that ended: its result says why. A page supplied: the read goes on; anything else ends the read with it)
        if let Some(r) = rq.node.result() {
            rq.node.clear_result();
            if let Err(s) = r {
                finish(env, addr, Err(s));
                return;
            }
        }
        match read_some(mem, rq) {
            Got::Done => {
                finish(env, addr, Ok(()));
                return;
            }
            Got::Failed(s) => {
                finish(env, addr, Err(s));
                return;
            }
            Got::Need(need) if need.pager == kcore::aspace::FENCE_PAGER => {
                // (a walk holds the page off: this thread waits for it, as `vmo_read` does, and reads again. A kill of this thread does not end the wait and so not the read:
                // the request is another process's, and nothing but its own outcomes end it)
                env.fence_wait(need);
            }
            Got::Need(need) => match register(env, mem, rq, need, finder) {
                Registered::Waiting => return,
                Registered::Again => {}
                Registered::Ends(s) => {
                    finish(env, addr, Err(s));
                    return;
                }
                Registered::Closed => {
                    stats::FREED_BY_STEPPER.fetch_add(1, Ordering::Relaxed);
                    free(env, addr);
                    return;
                }
            },
        }
    }
}

/// The bytes one section-run of a read takes (`Vmos::read_step_into`, itself sliced by the walk's budget): the hold of the family's section is bounded by this, as a `vmo_read`'s is
/// by its slices (KW1).
const STEP_BYTES: usize = 16 * 1024;

/// Read from the cursor into the buffer as far as the pages are there, `STEP_BYTES` at a time, **straight from the frames into the buffer** (no staging copy: `ReqDest`). The
/// cursor moves after each run; the bytes before a page that is not there are kept. A frame of its own (KT13).
#[inline(never)]
fn read_some<M: PhysMem>(mem: &mut dyn MemAccess<M>, rq: &ReadReq) -> Got {
    loop {
        let cursor = rq.cursor();
        let left = rq.length.saturating_sub(cursor);
        if left == 0 {
            return Got::Done;
        }
        let n = left.min(STEP_BYTES);
        let from = rq.offset.saturating_add(cursor as u64);
        if let Some(got) = read_run(mem, rq, (from, cursor), n) {
            return got;
        }
    }
}

/// The sections of one run of [`read_some`]: `n` bytes from byte `from` of the VMO into the buffer at `cursor`. `None`: the run is in the buffer and the cursor is past it; else what ended
/// the read. A frame of its own (KT13).
#[inline(never)]
fn read_run<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    rq: &ReadReq,
    (from, cursor): (u64, usize),
    n: usize,
) -> Option<Got> {
    let mut at = ReadAt::NEW;
    let id = rq.vmo;
    // (STR3: a read of a file VMO ends at its content size, read in the first section of the run, and answers short: the bytes it moved are its answer)
    let mut run = Run {
        n,
        short: false,
        first: true,
    };
    loop {
        let mut f = mem.fam(id);
        match read_slice(&mut f, rq, (from, cursor), (&mut run, &mut at)) {
            Ok(true) => {
                mem.end();
                rq.set_cursor(cursor.saturating_add(run.n));
                return run_done(run.short);
            }
            // (the slice's budget ended: the section ends and the next opens by the VmoRef, VID4)
            Ok(false) => mem.end(),
            Err(VmoError::NeedPager | VmoError::Busy) => {
                let need = f.vmos.take_need();
                mem.end();
                rq.set_cursor(cursor.saturating_add(at.done().min(run.n)));
                return Some(match need {
                    Some(n) => Got::Need(n),
                    None => Got::Failed(Status::BadState),
                });
            }
            // (STR3: a cut of the file moved the end under the read: what it read before is its answer)
            Err(VmoError::OutOfRange) if f.vmos.is_file_pager(id.id) => {
                return cut_short(mem, rq, cursor.saturating_add(at.done().min(run.n)));
            }
            Err(e) => {
                mem.end();
                return Some(Got::Failed(crate::vmo::read_status(e)));
            }
        }
    }
}

/// What one run of a read still has to move: the bytes (`n`, cut at a file's content size), whether the cut made it short, and whether the first section has still to look at the end.
struct Run {
    n: usize,
    short: bool,
    first: bool,
}

/// One section's slice of a run: in the first, the end of a file VMO a pager made (STR3: its content size, which cuts the run), then the bytes into the request's buffer
/// (`Vmos::read_step_into`). A frame of its own (KT13).
#[inline(never)]
fn read_slice<M: PhysMem>(
    f: &mut kcore::vmofam::Sec<'_, M>,
    rq: &ReadReq,
    (from, cursor): (u64, usize),
    (run, at): (&mut Run, &mut ReadAt),
) -> Result<bool, VmoError> {
    if core::mem::take(&mut run.first) {
        (run.n, run.short) = file_room(f.vmos, rq.vmo.id, from, (run.n, rq.file));
    }
    if run.n == 0 {
        return Ok(true);
    }
    let mut dest = rq.dest(cursor);
    f.vmos
        .read_step_into(f.mm, rq.vmo.id, from, run.n, &mut dest, at)
}

/// The end of a run that read all it asked: `None` to go on, or `Done` when a file's end made it short. A frame of its own (KT13).
#[inline(never)]
fn run_done(short: bool) -> Option<Got> {
    short.then_some(Got::Done)
}

/// A read the end of a file moved under (STR3): what it read before is its answer. A frame of its own (KT13).
#[inline(never)]
fn cut_short<M: PhysMem>(mem: &mut dyn MemAccess<M>, rq: &ReadReq, cursor: usize) -> Option<Got> {
    mem.end();
    rq.set_cursor(cursor);
    Some(Got::Done)
}

/// The bytes of a run of `n` from byte `from` that the file holds, and whether that is fewer than `n`. A read request on a **File** ends at the file's content size, whatever backs it (STR20; a pager's VMO
/// made without FILE ends at the VMO's size, `Vmos::file_extent`); on a VMO handle it is `n`, except for a file VMO a pager made (STR3), which ends at its content size. A frame of its own (KT13).
#[inline(never)]
fn file_room(
    vmos: &kcore::aspace::Vmos,
    id: u64,
    from: u64,
    (n, file): (usize, bool),
) -> (usize, bool) {
    if !file && !vmos.is_file_pager(id) {
        return (n, false);
    }
    let content = vmos.file_extent(id).map_or(0, |c| c.0);
    let room = usize::try_from(content.saturating_sub(from)).unwrap_or(usize::MAX);
    (room.min(n), room < n)
}

/// What the registration of a request found.
enum Registered {
    /// The request is linked (its pager's flush has run): it is an ender's now, and the step ends.
    Waiting,
    /// The page is there now: read again.
    Again,
    /// The read ends with this status.
    Ends(Status),
    /// The request was closed before it registered: the step frees it.
    Closed,
}

/// Register request `rq` with the pager `need` names, in the hold of that pager's `OBJ` that looks at the page, and flush. A frame of its own (KT13).
#[inline(never)]
fn register<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    rq: &ReadReq,
    need: PagerNeed,
    finder: Finder,
) -> Registered {
    let Some(obj) = crate::pager::need_object(mem, &need) else {
        // (no pager object to wait on: the pager died (PEER_CLOSED), or the VMO itself went, which the read says as it does for any destroyed VMO: BAD_HANDLE, AVR2 item 8)
        let tag = mem.fam(need.vmo).vmos.pager_of(need.vmo.id);
        mem.end();
        return if tag.is_some() || need.vmo == kcore::swap::ROOM_VMO {
            Registered::Ends(Status::PeerClosed)
        } else {
            Registered::Again
        };
    };
    // (S8: counted before the look at the page, which is made under the area's lock: a call that frees the slot after the look finds the count)
    let swap_page = kcore::swap::on()
        && need.vmo != kcore::swap::ROOM_VMO
        && kcore::swap::area_obj(u64::from(need.pager)).is_some();
    if swap_page && !rq.set_counted(true) {
        kcore::swap::waiting_enter();
    }
    // (the node is linked nowhere and the request is this step's: its key and its pager are written before the hold that registers it)
    rq.node.set_key(need.vmo, need.page);
    rq.set_pager(obj);
    let r = match pager_wait_begin(&*env, mem, &rq.node, need, obj) {
        Begin::Linked => {
            stats::REGISTERED.fetch_add(1, Ordering::Relaxed);
            // (from here the request is its pager's: the flush below touches the pager, never the record)
            pager_flush_as(env, mem, obj, finder);
            mem.end();
            return Registered::Waiting;
        }
        Begin::Present => Registered::Again,
        Begin::Failed(s) => Registered::Ends(s),
        Begin::Closed => Registered::Closed,
    };
    if swap_page && rq.set_counted(false) {
        kcore::swap::waiting_leave();
    }
    r
}

/// The step's last move: the outcome is stored, the word goes `COMPLETE`, then READABLE is raised under the request's `OBJ` (by the id read before the move: the object may be gone
/// the moment the word says COMPLETE, and then names nothing). A request closed meanwhile is freed instead. After this the step touches nothing of the record.
#[inline(never)]
fn finish<E: Env + ?Sized>(env: &mut E, addr: usize, outcome: Outcome) {
    let rq = req_at(addr);
    let obj = rq.obj();
    rq.set_outcome(outcome);
    if rq.word().complete() {
        stats::COMPLETED.fetch_add(1, Ordering::Relaxed);
        // (negative control `fault-aread-no-raise`: READABLE is never raised)
        if let (Some(obj), false) = (obj, cfg!(feature = "fault-aread-no-raise")) {
            env.raise_readable(obj);
        }
    } else {
        stats::FREED_BY_STEPPER.fetch_add(1, Ordering::Relaxed);
        free(env, addr);
    }
}

/// **The one free** (AR1): the charge credited (the record's kernel bytes, the buffer's queued data), the job's use dropped, the record and its buffer given back. Called by whoever the
/// word named the owner of a closed request, once.
#[inline(never)]
pub fn free<E: Env + ?Sized>(env: &mut E, addr: usize) {
    let rq = req_at(addr);
    let (job, kbytes, ibytes) = (rq.job, rq.kbytes, rq.ibytes);
    if rq.set_counted(false) {
        kcore::swap::waiting_leave();
    }
    // (negative control `fault-aread-no-credit`: the free gives the charge back to nobody)
    if !cfg!(feature = "fault-aread-no-credit") {
        env.jobs().at(|j| {
            j.credit(job, Resource::KernelBytes, kbytes);
            j.credit(job, Resource::IpcBytes, ibytes);
            j.release(job);
        });
    }
    free_req(addr);
    stats::FREED.fetch_add(1, Ordering::Relaxed);
}

/// The request's handle was closed and its object destroyed (`addr` is the destroyed body's record): the close of AR1. No lock held. A frame of its own (KT13).
#[inline(never)]
pub fn close<E: Env + ?Sized>(env: &mut E, addr: usize) {
    use kcore::aread::Close;
    let rq = req_at(addr);
    let unlinked_here = |p: Option<ObjId>, mark: &dyn Fn() -> bool| -> Option<bool> {
        let p = p?;
        ipc::with_pager(env.reg(), p, |pg| {
            // (under the pager's `OBJ`: no ender of it can move the word now. The mark is set only if the request is still registered as it was, and then the node is linked in
            // this index: it is taken out in the same hold)
            if !mark() {
                return false;
            }
            // (negative control `fault-aread-no-unlink`: the node stays in the index of a request that is freed)
            if !cfg!(feature = "fault-aread-no-unlink") {
                env.list(&mut pg.waiters, &mut |w| {
                    let _ = w.remove_own(&rq.node);
                    // (negative control `fault-aread-walks-index`: a close that looks at every waiter of the pager: the cost grows with the number waiting)
                    #[cfg(feature = "fault-aread-walks-index")]
                    {
                        let mut out = alloc::vec![(0 as Tid, 0u64, 0u64, 0u8); 20_000];
                        let _ = kcore::pager::first_waiters(w, &mut out);
                    }
                });
            }
            true
        })
    };
    match rq.word().close(|| rq.pager(), unlinked_here) {
        Close::Free => {
            stats::CLOSE_COMPLETE.fetch_add(1, Ordering::Relaxed);
            free(env, addr);
        }
        Close::Unlinked => {
            stats::CLOSE_REGISTERED.fetch_add(1, Ordering::Relaxed);
            free(env, addr);
        }
        Close::Handed => {
            stats::CLOSE_STEPPING.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What `vmo_read_result` found: the outcome (0 for OK, else the status code), the length read (0 for a failed read) and the bytes.
#[derive(Debug)]
pub struct ResultOut {
    pub outcome: u64,
    pub actual: usize,
    pub bytes: Vec<u8>,
}

/// The bytes `vmo_read_result` copies out under one hold of the request's `OBJ`: a bounded piece (KW1), the hold retaken for each.
pub const RESULT_CHUNK: usize = 4096;

/// `vmo_read_result`'s first look, under the request's `OBJ` (the object, and so the record, outlives it): **the handle is resolved here, once**: its object, the outcome (0 for OK,
/// else the status code) and the length the read returns (0 for a failed read). BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no READ), SHOULD_WAIT (not complete), BUFFER_TOO_SMALL (the read
/// succeeded and `capacity` is below its length). Allocates nothing and changes nothing.
#[inline(never)]
pub fn result_look(
    reg: &kcore::object::Registry<ipc::KObj>,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
    capacity: u64,
) -> Result<(ObjId, u64, usize), Status> {
    let obj = ipc::read_request_of(reg, handles, h)?;
    let (outcome, len) = ipc::with_read_request(reg, obj, |addr| {
        let rq = req_at(addr);
        match rq.outcome() {
            None => Err(Status::ShouldWait),
            Some(Ok(())) if capacity < rq.length as u64 => Err(Status::BufferTooSmall),
            // (STR3: the bytes the read moved, which are fewer than its length when a file's end cut it)
            Some(Ok(())) => Ok((0, rq.cursor())),
            Some(Err(s)) => Ok((i64::from(s.code()) as u64, 0)),
        }
    })
    .ok_or(Status::BadHandle)??;
    Ok((obj, outcome, len))
}

/// One piece of the result's copy: up to `out.len()` bytes from `at`, into `out`, under the request's `OBJ` (taken by `obj`, the look's: the handle is not resolved again). The request
/// must still be what the look saw: complete, successful, of length `len` (a request is complete for good, so only its closing can change the answer). BAD_HANDLE when the object is
/// gone (the handle was closed between the look and now: the caller's own doing). Bounded by `out`; the caller retakes the hold for each piece.
#[inline(never)]
pub fn result_piece(
    reg: &kcore::object::Registry<ipc::KObj>,
    obj: ObjId,
    (at, len): (usize, usize),
    out: &mut [u8],
) -> Result<usize, Status> {
    ipc::with_read_request(reg, obj, |addr| {
        let rq = req_at(addr);
        if rq.cursor() != len || !matches!(rq.outcome(), Some(Ok(()))) {
            return Err(Status::BadState);
        }
        Ok(rq.take_bytes(at, out))
    })
    .ok_or(Status::BadHandle)?
}

/// `vmo_read_result`'s whole look for the host tests: the first look, the room made, then the pieces.
pub fn result_in(
    reg: &kcore::object::Registry<ipc::KObj>,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
    capacity: u64,
) -> Result<ResultOut, Status> {
    let (obj, outcome, len) = result_look(reg, handles, h, capacity)?;
    let mut bytes = result_room(len)?;
    let mut n = 0usize;
    while n < len {
        let end = n.saturating_add(RESULT_CHUNK).min(len);
        let piece = bytes.get_mut(n..end).ok_or(Status::BadState)?;
        let got = result_piece(reg, obj, (n, len), piece)?;
        n = n.saturating_add(got);
        if got == 0 {
            break;
        }
    }
    bytes.truncate(n);
    Ok(ResultOut {
        outcome,
        actual: n,
        bytes,
    })
}

/// The room for `len` bytes of a result: NO_MEMORY when the kernel has none (the call's only allocation, made with no lock held).
pub fn result_room(len: usize) -> Result<Vec<u8>, Status> {
    let mut bytes: Vec<u8> = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| Status::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

/// `vmo_read_result`'s copy to the caller's buffer, with no lock but the caller's address space's (OD161: nothing was taken, so a buffer that fails changes nothing): the buffer
/// checked writable (INVALID_ARGS), then the bytes copied. A frame of its own (KT13).
#[inline(never)]
pub fn copy_out<M: PhysMem>(
    (aspace, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    buf: u64,
    bytes: &[u8],
) -> Result<(), Status> {
    kcore::usercopy::verify_writable_in(aspace, mem, buf, bytes.len())?;
    kcore::usercopy::copy_to_user_verified_in(aspace, mem, buf, bytes)
}
