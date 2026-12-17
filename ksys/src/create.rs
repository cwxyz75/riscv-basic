//! `process_create` (TS3c): a new process in the Created state, charged to a job, with its page table sharing the kernel half. The kernel's two
//! machine facts, whether the kernel half of its own table still matches the snapshot and the kernel table itself, are passed in.

use crate::{AsProcCx, ProcCx, ProcInner, ProcParts, ProcRoom, ProcTable, Process};
use abi::status::Status;
use kcore::aspace::AddressSpace;
use kcore::fbox::FBox;
#[allow(unused_imports)]
use kcore::job::JobsAt;

use kcore::handle::MAX_SLOTS as MAX_HANDLES;
use kcore::ipc::{self, Quota};
use kcore::job::{Resource, PROCESS_RECORD_BYTES};
use kcore::pagetable::{PageTable, PhysMem};
use kcore::Mm;
use klock::aslock::AsCell;

/// `process_create(job_handle) -> handle` (SYSCALLS.md): `a[0]` names the job the process is charged to (MANAGE), or 0 for the caller's own.
/// `stack_hint` is where this process's `thread_spawn` stacks start looking for a gap (HD2: a random page of the stack arena's lower half, or its base).
/// `kernel_half_ok` is whether the kernel's page-table half is still as snapshotted; `kernel` its table.
///
/// The three steps in one, for a caller that holds nothing across them (the host tests). The kernel runs them apart ([`process_create_charge`],
/// [`process_create_build`], [`process_create_publish`]), holding its memory locks for the build alone: the charge and the publish take objects, and
/// an object lock comes before the ledger's gate and `FRAME` (OSP4 part 2, charge-then-publish).
#[allow(clippy::too_many_arguments)] // (the machine's parts, as the other calls take them)
#[inline(never)]
pub fn process_create<M: PhysMem>(
    us: &mut impl AsProcCx,
    mm: &mut Mm<M>,
    jobs: &mut dyn JobsAt,
    kernel: &PageTable,
    kernel_half_ok: bool,
    me: u64,
    stack_hint: u64,
    a: [u64; 6],
) -> Result<u64, Status> {
    let payer = process_create_charge(us, jobs, kernel_half_ok, me, a)?;
    let built = match process_create_build(us, mm, jobs, kernel, payer, stack_hint) {
        Ok(b) => b,
        Err(e) => {
            process_create_unbuilt(us, jobs.heads(), payer);
            return Err(e);
        }
    };
    process_create_publish(us, jobs, &mut |t| PageTable::destroy_user(t, mm), me, built)
}

/// What [`process_create_build`] made, before the process's object exists: the payer charged, the page table and the record.
#[must_use = "a built process is published or undone (`process_create_publish` does both)"]
pub struct CreateBuilt {
    payer: kcore::job::Payer,
    table: PageTable,
    record: FBox<Process>,
    tag: kcore::asid::AsTag,
    room: ProcRoom,
}

/// `process_create`'s first step: the backstops, then the payer named by `a[0]` (its handle is looked up: objects are taken) charged a process, its
/// record and its root table's frame, and the process counted in its job's `direct` (JBO1: in the section that resolved the handle, under the caller's
/// `HT`). The ledger is reached through `jobs` charge by charge (OSP4 part 2: stay outside the ledger's gate across it).
#[inline(never)]
pub fn process_create_charge(
    us: &mut impl AsProcCx,
    jobs: &mut dyn JobsAt,
    kernel_half_ok: bool,
    me: u64,
    a: [u64; 6],
) -> Result<kcore::job::Payer, Status> {
    let us = &mut us.proc_cx();
    // (the process's unit of the backstop: it goes back with every refusal below, and at the teardown that takes the record out of the table)
    if !kernel_half_ok || !us.reserve_process() {
        return Err(Status::NoMemory);
    }
    charge_create(us, jobs, me, a[0]).inspect_err(|_| us.release_process())
}

/// `process_create`'s second step, under the memory locks and taking no object or job lock: the page table and the record. On `Err`
/// what [`process_create_charge`] charged to the ledger goes back; the caller then gives back the job's count with [`process_create_unbuilt`], after
/// the memory locks (it may release the job object's structure reference: an object comes before the ledger's gate and `FRAME`).
#[inline(never)]
pub fn process_create_build<M: PhysMem>(
    us: &mut impl AsProcCx,
    mm: &mut Mm<M>,
    jobs: &mut dyn JobsAt,
    kernel: &PageTable,
    payer: kcore::job::Payer,
    stack_hint: u64,
) -> Result<CreateBuilt, Status> {
    let us = &mut us.proc_cx();
    let job = payer.job();
    let Some(table) = PageTable::new_with_kernel_half(mm, kernel) else {
        give_back(jobs, job);
        return Err(Status::NoMemory);
    };
    // (KT9, T177: everything that can fail for want of memory comes first, before the object exists; what follows allocates nothing. The cell comes from the
    // pool, the record and its handle table are fallible boxes, the table has room)
    let tag = us.asids.alloc();
    match make_record(us, job, stack_hint) {
        Ok((record, room)) => Ok(CreateBuilt {
            payer,
            table,
            record,
            tag,
            room,
        }),
        Err(e) => {
            PageTable::destroy_user(table, mm);
            give_back(jobs, job);
            Err(e)
        }
    }
}

/// `process_create`'s last step, holding no memory lock: the process's object and the creator's handle, the record put in the table, and the job's
/// signals. On `Err` everything goes back; the page table through `drop_table` (the caller takes its memory locks for it, after the objects).
#[inline(never)]
pub fn process_create_publish(
    us: &mut impl AsProcCx,
    jobs: &mut dyn JobsAt,
    drop_table: &mut dyn FnMut(PageTable),
    me: u64,
    built: CreateBuilt,
) -> Result<u64, Status> {
    let us = &mut us.proc_cx();
    let job = built.payer.job();
    let h = publish(us, jobs, drop_table, me, built)?;
    // (the job and its ancestors have a process now: their NO_PROCESSES falls, T308)
    ipc::sync_job_signals(&mut us.objs(), jobs, job);
    Ok(h)
}

/// The job the new process is charged to (`process_create`): the one named by the handle in `a0` (MANAGE), or the caller's own when `a0` is 0;
/// counted in the job's `direct` (JBO1: at the admission, in the section that resolved the handle, so a racing close of the job's last handle cannot
/// strand the creation), then charged a process, its record and the root page table's frame, and retained. Nothing is charged or counted on `Err`. A
/// frame of its own (KT13).
#[inline(never)]
fn charge_create(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    me: u64,
    a0: u64,
) -> Result<kcore::job::Payer, Status> {
    let creator = us.procs.get(&me).ok_or(Status::BadState)?;
    // (the job handle's checks, then the job's creation policy, AC4; nothing is charged before both, and the charges take the payer it gives, T329)
    let payer = crate::payer_admit(
        &us.reg,
        &creator.handles,
        creator.job,
        jobs,
        (a0, abi::deny::PROCESS),
    )?;
    let job = payer.job();
    // (JBO1: the process counts in its job from here; the caller's `HT` holds the handle, or the caller's own process holds its own job)
    ipc::job_direct_up(&mut us.objs(), jobs.heads(), job)?;
    if let Err(e) = charge_process(jobs, job) {
        ipc::job_direct_down(&mut us.objs(), jobs.heads(), job);
        return Err(e);
    }
    // (room in the index of the job's own processes, under the job's lock alone and before the memory locks (LGS3: `JOB` comes before `FRAME`):
    // the insert in `publish` allocates nothing, T335 F. Room left over by a creation refused later is room for the next)
    if jobs.at(|jl| jl.reserve_member(job)).is_err() {
        give_back(jobs, job);
        ipc::job_direct_down(&mut us.objs(), jobs.heads(), job);
        return Err(Status::NoMemory);
    }
    Ok(payer)
}

/// `charge_create`'s charges: a process, its record and its root table's frame, and a use of the job, all or nothing.
fn charge_process(jobs: &mut dyn JobsAt, job: kcore::job::JobId) -> Result<(), Status> {
    // (the three charges and their rollback in one take of the ledger: all or nothing against another hart's charges, J1)
    jobs.at(|jl| {
        jl.charge(job, Resource::Processes, 1)?;
        // the kernel's record of the process (T294)
        if let Err(e) = jl.charge(job, Resource::KernelBytes, PROCESS_RECORD_BYTES) {
            jl.credit(job, Resource::Processes, 1);
            return Err(e);
        }
        // and its root page table, a frame of kernel memory (OD152: kernel bytes that take the machine's commit)
        if let Err(e) = jl.charge_frames(job, 1) {
            jl.credit(job, Resource::KernelBytes, PROCESS_RECORD_BYTES);
            jl.credit(job, Resource::Processes, 1);
            return Err(e);
        }
        jl.retain(job);
        Ok(())
    })
    .map_err(crate::job_status)
}

/// `process_create`'s build refused (`process_create_build`'s `Err`, which gave the ledger's charges back): the process's count in its job goes back
/// (JBO1), holding no memory lock. It may release the job object's structure reference (the object lives on while a handle names it).
pub fn process_create_unbuilt(
    us: &mut impl AsProcCx,
    heads: &kcore::jobhead::JobHeads,
    payer: kcore::job::Payer,
) {
    let us = &mut us.proc_cx();
    us.release_process();
    ipc::job_direct_down(&mut us.objs(), heads, payer.job());
}

/// What `charge_create` charged, given back.
fn give_back(jobs: &mut dyn JobsAt, job: kcore::job::JobId) {
    jobs.at(|jl| {
        jl.credit_frames(job, 1);
        jl.credit(job, Resource::KernelBytes, PROCESS_RECORD_BYTES);
        jl.credit(job, Resource::Processes, 1);
        jl.release(job);
    });
}

/// Everything `process_create` took goes back: the clock, the address space's cell (it is the record's alone: it goes back to the pool, and the rest of the
/// record is dropped in its box, not copied out: KT13), the page table and the job's charge.
#[inline(never)]
fn undo_publish(
    us: &mut ProcCx<'_>,
    drop_table: &mut dyn FnMut(PageTable),
    jobs: &mut dyn JobsAt,
    job: kcore::job::JobId,
    table: PageTable,
    record: FBox<Process>,
) {
    let cell = alloc::sync::Arc::clone(&record.aspace);
    us.clocks.free(record.clock);
    drop(record);
    us.as_pool.give(cell);
    drop_table(table);
    give_back(jobs, job);
    us.release_process();
    // (JBO1: and its count in the job, holding no memory lock)
    ipc::job_direct_down(&mut us.objs(), jobs.heads(), job);
}

/// The end of `process_create`: the process's object and the creator's handle to it, then the record armed with its address space and put in the
/// table under the object's koid, which is the process's id (KERNEL-V1-SPEC 3.3, CNT1: the koid admission is the id's refusal, so a process id is never
/// issued twice and the counter never wraps; allocates nothing after the object). On `Err` everything `process_create` took goes back. A frame of its own (KT13).
#[inline(never)]
fn publish(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    drop_table: &mut dyn FnMut(PageTable),
    me: u64,
    built: CreateBuilt,
) -> Result<u64, Status> {
    let CreateBuilt {
        payer,
        table,
        record,
        tag,
        room,
    } = built;
    let job = payer.job();
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    let (handle, obj, pid) = match make_object(objs, shared, jobs, (me, payer)) {
        Ok(x) => x,
        Err(e) => {
            // (the creator is gone, or the object was refused: everything `process_create` took goes back all the same, the clock and the cell included)
            undo_publish(us, drop_table, jobs, job, table, record);
            return Err(e);
        }
    };
    install(
        objs,
        &shared.procs,
        (record, room),
        (table, tag),
        (pid, job, obj),
    );
    jobs.at(|jl| jl.add_member(job, pid));
    Ok(handle.0)
}

/// The new process's object and the creator's handle to it (the creator's `HT` is held). A frame of its own (KT13).
#[inline(never)]
fn make_object(
    objs: &mut ipc::Kobjs,
    shared: &crate::Shared,
    jobs: &mut dyn JobsAt,
    (me, payer): (u64, kcore::job::Payer),
) -> Result<(abi::Handle, kcore::object::ObjId, u64), Status> {
    let creator = shared.procs.get(&me).ok_or(Status::BadState)?;
    ipc::process_object_create_own_in(
        objs,
        creator.handles.held_mut(),
        true,
        &mut Quota::new(jobs, payer),
    )
}

/// The record armed for process `pid` (its space, its table's lock instance, its object and clock) and put in the table: allocates nothing (the room was
/// reserved). A frame of its own (KT13).
#[inline(never)]
fn install(
    objs: &mut ipc::Kobjs,
    procs: &ProcTable,
    (mut record, room): (FBox<Process>, ProcRoom),
    (table, tag): (PageTable, kcore::asid::AsTag),
    (pid, job, obj): (u64, kcore::job::JobId, kcore::object::ObjId),
) {
    // (every key of the table is the koid of a process object that was made, and koids are never issued twice: no entry is there already)
    debug_assert!(
        !procs.contains_key(&pid),
        "a process id is a koid, issued once"
    );
    arm_space(&mut record, table, (pid, job));
    record.aspace.set_tag(tag);
    record.handles.set_pid(pid);
    record.set_obj(obj);
    record.set_instance(pid);
    ipc::process_set_clock(objs, obj, record.clock);
    procs.insert(pid, record, room);
}

/// The record's pooled cell armed with the process's address space, metered to its job (its regions' records and tables are charged to it: T297). A pooled
/// cell is held by the pool alone, so arming cannot fail. A frame of its own (KT13).
#[inline(never)]
fn arm_space(record: &mut FBox<Process>, table: PageTable, (pid, job): (u64, kcore::job::JobId)) {
    let counter = record.aspace.counter();
    let armed = AsCell::arm(
        &mut record.aspace,
        pid,
        new_space(table, (pid, job), counter),
    );
    debug_assert!(armed.is_ok(), "a pooled address-space cell is shared");
}

/// The process's address space over its first table, metered to its job. A frame of its own (KT13: the space has grown with the record of the frees of
/// tables, T372, and a frame holds it more than once).
#[inline(never)]
fn new_space(
    table: PageTable,
    (pid, job): (u64, kcore::job::JobId),
    counter: kcore::aspace::TableCount,
) -> AddressSpace {
    let mut aspace = AddressSpace::new_owned_in(table, pid, counter);
    aspace.set_meter(job);
    aspace
}

/// The new process's handle table in its box, over the cell's growth note and directory; `None` without memory. A frame of its own (KT13).
#[inline(never)]
fn handle_cell(cell: &AsCell) -> Option<FBox<klock::htcell::HtCell>> {
    FBox::try_new(klock::htcell::HtCell::new(
        0,
        MAX_HANDLES,
        cell.handle_growth().clone(),
        cell.handle_dir().clone(),
    ))
    .ok()
}

/// A new process's `PROC` lock (`None`: no memory). A frame of its own (KT13).
#[inline(never)]
fn proc_lock(stack_hint: u64) -> Option<crate::proc::ProcLock> {
    Process::lock_box(ProcInner {
        stack_hint,
        ..Default::default()
    })
}

/// `process_create`'s allocations, before the object exists (KT9, T177): a pooled address-space cell, the handle table's box, the record's box with the
/// record in it, and the table's room. `NoMemory`: nothing is kept (the cell
/// goes back to the pool). A frame of its own (KT13).
#[inline(never)]
fn make_record(
    us: &mut ProcCx<'_>,
    job: kcore::job::JobId,
    stack_hint: u64,
) -> Result<(FBox<Process>, ProcRoom), Status> {
    let cell = us.as_pool.take().ok_or(Status::NoMemory)?;
    // (its lock's instance is the process id, which the process object gives when it is made: `set_pid`, in `publish`)
    let Some(handles) = handle_cell(&cell) else {
        us.as_pool.give(cell);
        return Err(Status::NoMemory);
    };
    let (Some(boxed), Some(lock), Ok(room)) =
        (FBox::room(), proc_lock(stack_hint), ProcTable::room())
    else {
        us.as_pool.give(cell);
        return Err(Status::NoMemory);
    };
    // (the process's CPU clock: a record of a table made at boot with a slot for every process the backstop allows and for every slot a dead process's
    // threads hold until reaped (at most one for each kernel-stack slot), so a full table is not expected; it is refused all the same, not a process with no clock, T335 F)
    let Some(clock) = us.clocks.alloc() else {
        us.as_pool.give(cell);
        return Err(Status::NoMemory);
    };
    // (the record is built in its box: KT13)
    let record = boxed.fill_with(move || {
        Process::with_lock(
            ProcParts {
                aspace: cell,
                handles,
                job,
                obj: None,
                detached: true,
                clock,
            },
            lock,
        )
    });
    Ok((record, room))
}
