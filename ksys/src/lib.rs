//! The kernel's syscall layer on the host (TS3, KERNEL-V1-SPEC): argument checks and the calls on handles, events, channels,
//! sockets and ports, written against a small trait for everything the machine does (the user's memory, the job ledger) so that the
//! real code runs under host tests with a fake machine. `kernel/src/user/` keeps the parts that need the machine (address spaces,
//! processes, threads, waits) and calls in here for these.
//!
//! `forbid(unsafe_code)`, `no_std` + `alloc`: nothing here touches hardware.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::large_stack_frames)] // KT13 (T289): no frame over 1 KiB (`clippy.toml`): this code runs on the kernel stack too
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::panic,
        clippy::unreachable
    )
)]

extern crate alloc;

pub use kcore::refuse;
pub mod aread;
mod create;
mod entry;
pub use entry::{entry, Entry};
mod handles;
pub mod stream;
pub use handles::{call_tables, reads_handles_only, Handles, TableNeed};
mod info;
pub use info::{
    info_record, object_get_info_in, object_set_name_in, InfoCtx, NameCtx, SchedReading,
};
pub mod iodomain;
mod job;
mod lifecycle;
pub mod pager;
mod proc;
pub mod reclaim;
pub mod roots;
pub mod rounds;
mod spaces;
pub use spaces::{
    call_spaces, call_spaces_with, clone_source, spawn_target, start_target, Held, Owners, Procs,
    SpaceNeed, Spaces,
};
pub mod collect;
pub mod fence;
pub mod part;
mod sockvec;
pub mod spaceop;
mod state;
pub mod swap;
mod thread;
mod vmo;
mod wait;
pub mod walks;
pub use create::{
    process_create, process_create_build, process_create_charge, process_create_publish,
    process_create_unbuilt, CreateBuilt,
};
pub use walks::{copy_sync_all, MemCtx, VmoWalk, WalkEnd, WithMem};
pub mod exception;
pub use job::{job_call, job_ledger_call, job_object_destroyed, job_status, process_left_job};
pub use lifecycle::{
    job_cap_threads, job_kill_begin, job_kill_next, job_set_sched, job_set_sched_own, kill_target,
    live_batch, stop_target, thread_set_sched_target, thread_target, SchedTarget, CAP_BATCH,
};
#[cfg(feature = "host")]
pub use part::HostParts;
pub use part::{Locked, PartDir, PendingRegs, UThread, UserPart};
pub use proc::{
    attach_clone_child, clone_handles_begin, clone_handles_cancel, clone_handles_step,
    cut_strangers, is_mem_call, lib_map, lib_unmap, map_info_begin, map_info_count,
    map_info_finish, mem_call, place_anywhere, proc_call, proc_call_prebuilt, process_op_end,
    process_protect_begin, process_protect_end, process_protect_step, process_replace_abort,
    process_replace_begin, process_replace_end, process_replace_step, process_unmap_begin,
    process_unmap_end, process_unmap_end_step, process_unmap_step, put_process, tables_current,
    tables_prepare, tables_step, tables_undo_step, uncommitted_gap, visit_in, visit_owner,
    visit_with, vmo_range_begin, vmo_range_finish, vmo_range_next_owner, vmo_range_take,
    vmo_range_unmap_in, vmo_range_unmap_owner, vmo_seal_in, AsCall, CallCtx, CloneRun, LibRange,
    LibSeg, Machine, MapInfoCall, NoMap, PCtx, PlanCheck, ProcGuard, ProcInner, ProcParts, ProcRec,
    ProcRoom, ProcShared, ProcState, ProcTable, Process, ProtectCall, RangeBatch, RangeCall,
    RemovedProc, ReplaceCall, Shoot, SpawnStack, StartMap, TablePlan, UnmapCall,
    MAP_INFO_SLICE_LEAVES, PROC_SHARDS_PER_HART, TABLE_CHUNK_PAGES, UNMAP_STEP_PTES,
};
pub use rounds::{
    map_rounds, map_section, map_section_with, spawn_rounds, MapEnd, MapOps, MapRound, SpawnOps,
    Stale,
};
pub use state::{
    hart, host_cells, host_kobjs, AsProcCx, Left, ProcCx, Shared, ThreadStart, Unit, UserState,
    PROCESS_BATCH, THREAD_BATCH,
};
#[cfg(feature = "host")]
pub use thread::process_start_sections;
pub use thread::{
    charge_thread, charge_thread_sized, clamp_prio, credit_thread, credit_thread_sized,
    initial_general, part_resume, part_suspend, process_start, process_start_abandoned,
    process_start_commit, process_start_record, process_start_reserve, process_start_room_fit,
    process_start_room_off, process_start_unmap, spawn_pre, suspend_flags, thread_blocks,
    thread_is_suspended, thread_registered_by_spawner, thread_registered_locked, thread_resume,
    thread_self, thread_spawn, thread_spawn_locked, thread_spawn_plan, thread_spawn_planned,
    thread_spawn_pre, thread_spawn_record, thread_spawn_sections, thread_state_target,
    thread_stop_pending, thread_suspend, thread_suspend_forget, thread_unparked, total_threads,
    Spawn, SpawnErr, SpawnRecord, StartRecord, KSTACK_PAGES, SPAWN_SLICED,
};
pub use vmo::{
    commit_right, vmo_and_rights, vmo_call, vmo_commit_resolved, vmo_create_hot_args,
    vmo_create_large_abort, vmo_create_large_begin, vmo_create_large_finish, vmo_create_large_step,
    vmo_create_store, vmo_create_unmake, vmo_links, vmo_rw_resolved, vmo_view_object, write_claim,
    LargeMake, LINKS_STAT_MAX,
};
pub use wait::{
    channel_call_end, channel_call_keep_failed, channel_call_park, channel_call_ready,
    channel_call_reply, channel_call_reply_deferred, channel_call_resume, channel_call_send,
    channel_call_send_staged, channel_call_unroomed, channel_call_waits_again, encode_record,
    futex_flags, futex_pi_maps_shared, futex_pi_peek, futex_pi_resolve, futex_pi_word_of_owner,
    futex_pi_word_poisoned, futex_pi_word_present, futex_requeue, futex_requeue_resolve,
    futex_wait_check, futex_wait_enqueue, futex_wait_report, futex_wait_resolve,
    futex_wait_resolve_in, futex_wake, futex_wake_args, futex_wake_in, futex_wake_key,
    futex_wake_keyed, futex_wake_resolve, object_wait_bytes_check, object_wait_check,
    object_wait_report, port_poll_many, port_wait_many_check, port_wait_many_report,
    reply_wait_args, reply_wait_record, settle_need, settle_step, settle_verdict, write_records,
    Call, FutexCheck, FutexFlags, FutexWord, HeldSlots, ObjectWait, PiWord, ReplyWait, RequeueWord,
    SettleStep, WakeArgs,
};

use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use alloc::vec::Vec;
use kcore::handle::HandleTable;
use kcore::hview::Lookup;
use kcore::ipc::{self, Kobjs, ReadError};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::job::{JobId, Payer};
use kcore::pagetable::PhysMem;
use kcore::usercopy::{copy_from_user_in, copy_to_user_in, read_versioned_in, verify_writable_in};
use kcore::vmofam::MemAccess;

/// The failure half of a syscall's reply: the status and the two result registers some errors carry.
pub type ReplyErr = (Status, Option<u64>, Option<u64>);
/// A syscall's reply: the success values (`a1`, `a2`) or a failure.
pub type Reply = Result<(Option<u64>, Option<u64>), ReplyErr>;

/// The six calls that answer QUOTA or NO_MEMORY at once and wait for nothing, and so **ask** the collector for a pass when they refuse (SFU7, OD306): `vmo_create`,
/// `process_create`, `thread_spawn`, `job_create`, `channel_write` and `channel_reply` (their refusal for the queue meter: QUOTA for the peer's job, NO_MEMORY for the
/// budget; a reply is staged in the call's record, which the same meter counts, CALL2). (The six creating calls of KSC6 wait for the pass and are not here.)
pub const ASK_ON_REFUSAL: [usize; 6] = [
    abi::syscall::VMO_CREATE,
    abi::syscall::PROCESS_CREATE,
    abi::syscall::THREAD_SPAWN,
    abi::syscall::JOB_CREATE,
    abi::syscall::CHANNEL_WRITE,
    abi::syscall::CHANNEL_REPLY,
];

/// Is `n` one of [`ASK_ON_REFUSAL`]'s calls?
pub fn asks_on_refusal(n: usize) -> bool {
    ASK_ON_REFUSAL.contains(&n)
}

/// A refusal of status `status` (the reply's, if it was one) by call `n`, **in the section that refused it** (SFU7, OD306): QUOTA or NO_MEMORY from one of
/// [`ASK_ON_REFUSAL`]'s calls asks for a pass and lifts the collector (`Registry::on_refusal`), when garbage may exist. The caller wakes the collector outside the
/// section if `wake`, and lifts it in the section if `lift`. No wait, no sweep work, no other lock: the registry's flag is set under the lock the section holds.
pub fn ask_on_refusal(
    objs: &kcore::object::Shared<kcore::ipc::KObj>,
    n: usize,
    status: Option<Status>,
) -> kcore::object::Ask {
    if asks_on_refusal(n) && matches!(status, Some(Status::Quota | Status::NoMemory)) {
        objs.on_refusal()
    } else {
        kcore::object::Ask::default()
    }
}

/// The negative-control kernels' switches (the `fault-*` features of `kernel`): each is off in every real kernel.
#[derive(Clone, Copy, Default)]
pub struct Faults {
    /// `fault-skip-forced-touch`: the waiters registered through a replaced handle are not woken.
    pub skip_forced_touch: bool,
}

/// The calls that touch no memory and no ledger (T304, T204): one calling process's handles and the object registry, nothing else. A function that
/// takes this context cannot reach the VMO store, the job ledger or the frame database: the kernel runs it holding none of the three memory locks
/// (`obj_call`). The type is the proof: the host tests build it with no `Mm` at all.
pub struct ObjCtx<'a> {
    pub objs: Kobjs<'a>,
    /// The calling process's table: lookups take no lock, the first change takes its `HT` (`Handles`).
    pub handles: Handles<'a>,
    /// The job the process's new objects are charged to (read only: a call here charges nothing).
    pub job: JobId,
    pub faults: Faults,
    /// What the timer calls need of the machine: the time now, the hart, the calling thread's timer slack (OF1; read inside the section the call runs in).
    pub timer: kcore::timer::Env,
}

/// The calls that touch the job ledger and no memory (T304): [`ObjCtx`] plus the ledger. The kernel runs them
/// inside the ledger's gate alone (`ledger_call`), not `VMO` or `FRAME`, and without the caller's address space: nothing here can copy user memory.
pub struct JobCtx<'a> {
    pub o: ObjCtx<'a>,
    pub jobs: &'a mut dyn JobsAt,
    /// For a staged `channel_reply` that staged its reply: the call it answered (as [`Ctx::lent`]), for the caller to end the lend. Set by that call alone.
    pub lent: Option<kcore::ipc::CallTag>,
}

/// One calling process, as these calls see it: its handles and address space, and the kernel state the calls act on. User memory
/// goes through the real `kcore::usercopy` over whatever `PhysMem` the machine has (the direct map in the kernel, a `Vec` on the
/// host), so pointer rules are the kernel's own rules in both.
pub struct Ctx<'a, M: PhysMem> {
    pub objs: Kobjs<'a>,
    /// The calling process's table (see `ObjCtx::handles`; the kernel's section for these calls takes its `HT` before the locks after it).
    pub handles: Handles<'a>,
    /// The job the process's new objects are charged to (the ledger is `jobs`).
    pub job: JobId,
    /// The caller's address space, its `AS` taken at each reach of user memory and let go after it (OSP4 part 2: after the object locks).
    pub aspace: &'a mut dyn kcore::usercopy::SpaceAt,
    /// The VMOs (a family at a time, T305 B), the job ledger and the frames.
    pub mem: &'a mut dyn MemAccess<M>,
    pub faults: Faults,
    /// What the timer calls need of the machine (OF1): see [`ObjCtx::timer`].
    pub timer: kcore::timer::Env,
    /// Each job's scheduling slot (SCHED-SMP-SPEC 4.10): `job_create` resets the new job's and syncs the budgets.
    pub job_sched: &'a kcore::jobsched::JobSchedTable,
    /// The device windows a physical VMO may name (page-aligned `(start, end)` byte ranges, built from the device tree at boot: PL5).
    pub windows: &'a [(u64, u64)],
    /// Set when the caller copies a big `channel_read` or `socket_read` message out with no object's lock held (T215): the call leaves the message in
    /// `deferred` instead of copying it.
    pub defer_out: bool,
    pub deferred: Option<Deferred>,
    /// The call a channel call touched (L22, DC1, CALL2): for a `channel_read` that took a `channel_call` request, its caller (thread, call number) and its
    /// reply id, for the caller of the read to lend the reader that thread's priority after the call and to return the id in `a3`; for a `channel_reply` that
    /// staged a reply, the call it answered, for the caller to end the lend. Set by those calls alone.
    pub lent: Option<kcore::ipc::CallTag>,
}

/// What a write call's caller copied in for it (T215): the message or stream bytes, and the raw handle numbers of a message.
pub struct Staged {
    pub data: Vec<u8>,
    pub handles: Vec<u8>,
}

/// A big read that a call took or claimed and left for its caller to finish (T215, OD161): the destinations were checked against what it will take,
/// the bytes are here, and nothing has been taken yet. The caller copies them out with no object's lock held (`deferred_copy`), then takes the
/// object's lock again and commits (`deferred_commit`), or ends it with nothing taken (`deferred_abort`: a copy that failed, a caller killed meanwhile).
pub struct Deferred {
    pub bytes_at: u64,
    pub handles_at: u64,
    pub read: DeferredRead,
    /// A `socket_readv`'s buffers (IPK3): the bytes go to them in order instead of to `bytes_at`. `None` for every other read.
    pub iov: Option<alloc::boxed::Box<[kcore::iov::Iov]>>,
}

/// What a deferred read took or claimed.
#[derive(Debug)]
pub enum DeferredRead {
    /// A channel's message, held by the read (`ipc::hot::HeldRead`: its bytes are out, here; every other read skips it; its handles are moved at the
    /// commit). Boxed (KT13: the deferred read is in every call's context).
    Channel(kcore::fbox::FBox<ipc::hot::HeldRead>),
    /// The pages of the socket end a read took out of its queue (`ipc::ReadClaim`, IPK2): the bytes are in them, the read is the claim's alone, and the
    /// commit gives the pages read back (or `deferred_abort` puts them all back).
    Socket(ipc::ReadClaim),
}

impl Deferred {
    /// The bytes to copy out (a channel message's; a socket's are in pages: [`Deferred::len`] and [`Deferred::copy_to`]).
    pub fn data(&self) -> &[u8] {
        match &self.read {
            DeferredRead::Channel(held) => held.data(),
            DeferredRead::Socket(..) => &[],
        }
    }

    /// How many bytes the read delivers.
    pub fn len(&self) -> usize {
        match &self.read {
            DeferredRead::Channel(held) => held.data().len(),
            DeferredRead::Socket(claim) => claim.n(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many handles the read takes (their numbers are written at the commit, once they are in the table).
    pub fn handles(&self) -> usize {
        match &self.read {
            DeferredRead::Channel(held) => held.handles(),
            DeferredRead::Socket(..) => 0,
        }
    }
}

/// Messages and stream writes of at least this many bytes are copied outside any object's lock (T215): below it the extra lock round trip costs more than the copy.
pub const OUTSIDE_COPY_MIN: usize = 1024;

pub(crate) fn fail(s: Status) -> Reply {
    Err((s, None, None))
}

/// A 32-bit argument that is not a handle (rights, masks, flags) with high bits set names nothing and grants nothing, instead of being
/// silently truncated. Handles are 64 bits (AB1): a handle argument has no width rule, and a value that names nothing is BAD_HANDLE from the
/// table. `Some(status)`: the call is refused before it runs.
#[allow(clippy::indexing_slicing)] // INVARIANT: a is [u64; 6] and `over(i)` is called with constants below 6
pub fn wide_argument_error(n: usize, a: &[u64; 6]) -> Option<Status> {
    let over = |i: usize| a[i] > u64::from(u32::MAX);
    match n {
        nr::HANDLE_DUPLICATE | nr::HANDLE_REPLACE if over(1) => Some(Status::AccessDenied),
        nr::OBJECT_SIGNAL | nr::OBJECT_SIGNAL_PEER if over(1) || over(2) => {
            Some(Status::InvalidArgs)
        }
        _ => None,
    }
}

pub(crate) fn handle_list(args: &[u8]) -> Result<Vec<Handle>, Status> {
    let mut v = Vec::new();
    v.try_reserve_exact(args.len() / 8)
        .map_err(|_| Status::NoMemory)?;
    v.extend(
        args.as_chunks::<8>()
            .0
            .iter()
            .map(|c| Handle(u64::from_le_bytes(*c))),
    );
    Ok(v)
}

/// The calls on handles, events, sockets and ports that touch no memory and no ledger (T304): `handle_close`, `handle_duplicate`,
/// `handle_replace`, `object_signal`, `socket_shutdown`, `object_signals`, `channel_set_capacity`. `None`: `n` is not one of them (the caller tries
/// [`ledger_call_of`], then the calls over memory). The width of 32-bit arguments is checked by the caller with [`wide_argument_error`].
pub fn obj_call(n: usize, a: [u64; 6], c: &mut ObjCtx<'_>) -> Option<Reply> {
    let a = &a;
    Some(match n {
        nr::HANDLE_CLOSE => ipc_handle_close(a, c),
        nr::HANDLE_DUPLICATE => ipc_handle_duplicate(a, c),
        nr::HANDLE_REPLACE => ipc_handle_replace(a, c),
        nr::SOCKET_SHUTDOWN
        | nr::OBJECT_SIGNAL
        | nr::OBJECT_SIGNAL_PEER
        | nr::OBJECT_SIGNALS
        | nr::CHANNEL_SET_CAPACITY
        | nr::SOCKET_SET_CAPACITY
        | nr::SOCKET_SET_WATERMARK => ipc_simple(n, a, c),
        nr::TIMER_CANCEL => status_reply(
            ipc::timer_cancel_in(&mut c.objs, &c.handles, h(a, 0)).map(|()| (None, None)),
        ),
        // (CLK1: the second result is the cancelled answer of a `CANCEL_ON_SET` timer, 0 or 1)
        nr::TIMER_TAKE => status_reply(
            ipc::timer_take_answer_in(&mut c.objs, &c.handles, h(a, 0), &c.timer)
                .map(|(n, cancelled)| (Some(n), Some(u64::from(cancelled)))),
        ),
        _ => return None,
    })
}

/// A call that needs the job ledger and no memory (T304), decoded by [`ledger_call_of`] before the kernel enters the ledger's gate: every variant is run by
/// [`ledger_call`] (the match is exhaustive), so a call decoded here never reaches for memory and never falls through.
pub enum LedgerCall {
    /// `channel_create`, `socket_create`, `port_create`, `event_create`, `timer_create` (the syscall number): an object charged to the caller's job.
    Create(usize),
    /// `port_bind`, `port_rearm`, `port_unbind`, `port_queue` (the syscall number): a binding or a packet charged or credited, dead bindings pruned and credited.
    Port(usize),
    /// A `channel_write` (`channel`) or `socket_write` whose bytes the caller copied in before it took any object's lock (T215).
    StagedWrite { channel: bool, st: Staged },
    /// A `channel_reply` whose bytes and handle words the caller copied in before it took any object's lock (CALL3: a big reply's copy is not made under the memory locks).
    StagedReply(Staged),
    /// `job_set_nonpaged` (the syscall number): the ledger set, no user memory.
    Job(usize),
    /// `memory_pressure_create` (ORG4): a pressure object charged to the caller's job (or the one the call names), for a holder of the root resource.
    Pressure,
}

/// The ledger call `n` is, with the bytes the caller staged for a write; `None` when `n` is not one (the call needs memory, or is not this
/// layer's). A write is a ledger call exactly when its bytes were staged (T215: only a write is staged), so the call over memory never sees
/// staged bytes and copies a small write itself.
pub fn ledger_call_of(n: usize, staged: Option<Staged>) -> Option<LedgerCall> {
    match (n, staged) {
        (
            nr::CHANNEL_CREATE
            | nr::SOCKET_CREATE
            | nr::PORT_CREATE
            | nr::EVENT_CREATE
            | nr::TIMER_CREATE
            | nr::CLOCK_CREATE,
            _,
        ) => Some(LedgerCall::Create(n)),
        (nr::PORT_BIND | nr::PORT_REARM | nr::PORT_UNBIND | nr::PORT_QUEUE, _) => {
            Some(LedgerCall::Port(n))
        }
        (nr::CHANNEL_WRITE, Some(st)) => Some(LedgerCall::StagedWrite { channel: true, st }),
        (nr::SOCKET_WRITE, Some(st)) => Some(LedgerCall::StagedWrite { channel: false, st }),
        (nr::CHANNEL_REPLY, Some(st)) => Some(LedgerCall::StagedReply(st)),
        (nr::JOB_SET_NONPAGED, _) => Some(LedgerCall::Job(n)),
        (nr::MEMORY_PRESSURE_CREATE, _) => Some(LedgerCall::Pressure),
        _ => None,
    }
}

/// Run a call [`ledger_call_of`] decoded, over the ledger and no memory.
pub fn ledger_call(call: LedgerCall, a: [u64; 6], c: &mut JobCtx<'_>) -> Reply {
    let a = &a;
    match call {
        LedgerCall::Create(n) => ipc_create(n, a, c),
        LedgerCall::Port(n) => ipc_port(n, a, c),
        LedgerCall::StagedWrite { channel: true, st } => {
            status_reply(channel_write_staged(a, c, st).map(|()| (None, None)))
        }
        LedgerCall::StagedWrite { channel: false, st } => {
            status_reply(socket_write_staged(a, c, st).map(|n| (Some(n as u64), None)))
        }
        LedgerCall::StagedReply(st) => {
            status_reply(channel_reply_staged(a, c, st).map(|()| (None, None)))
        }
        LedgerCall::Job(n) => job::job_ledger_call(n, a, c),
        LedgerCall::Pressure => ipc_pressure(a, c),
    }
}

/// The calls on channels and sockets that copy user memory (a copy can commit a page): a write whose bytes were not staged, and every read.
/// `None`: `n` is not one of them. The kernel runs them holding the caller's address space and the three memory locks.
pub fn ipc_call<M: PhysMem>(n: usize, a: [u64; 6], c: &mut Ctx<'_, M>) -> Option<Reply> {
    let a = &a;
    Some(match n {
        nr::SOCKET_WRITE => sockvec::write(a, c, false),
        nr::SOCKET_WRITEV => sockvec::write(a, c, true),
        nr::SOCKET_READ => sockvec::read(a, c, false),
        nr::SOCKET_READV => sockvec::read(a, c, true),
        nr::CHANNEL_WRITE => ipc_channel_write(a, c),
        nr::CHANNEL_READ => ipc_channel_read(a, c),
        nr::CHANNEL_REPLY => ipc_channel_reply(a, c),
        nr::TIMER_SET => ipc_timer_set(a, c),
        nr::CLOCK_SET => ipc_clock_set(a, c),
        _ => return None,
    })
}

/// `a[i]` as a handle (`i` is a constant below 6).
fn h(a: &[u64; 6], i: usize) -> Handle {
    Handle(a.get(i).copied().unwrap_or(0))
}

#[inline(never)]
fn ipc_handle_close(a: &[u64; 6], c: &mut ObjCtx<'_>) -> Reply {
    c.handles
        .table()
        .close_bounded(&mut c.objs, h(a, 0))
        .map(|_| (None, None))
        .map_err(|e| (e, None, None))
}

#[inline(never)]
fn ipc_handle_duplicate(a: &[u64; 6], c: &mut ObjCtx<'_>) -> Reply {
    let nh = c
        .handles
        .table()
        .duplicate(&mut c.objs, h(a, 0), Rights(a[1] as u32))
        .map_err(|e| (e, None, None))?;
    Ok((Some(nh.0), None))
}

#[inline(never)]
fn ipc_handle_replace(a: &[u64; 6], c: &mut ObjCtx<'_>) -> Reply {
    let nh = c
        .handles
        .table()
        .replace(&mut c.objs, h(a, 0), Rights(a[1] as u32))
        .map_err(|e| (e, None, None))?;
    // (the negative-control kernel loses the wake of the waiters registered through the replaced handle: they must then sleep on, and the test that
    // guards the wake must fail)
    if c.faults.skip_forced_touch {
        c.objs.drop_wakes();
    }
    Ok((Some(nh.0), None))
}

/// The calls that make objects: a channel or a socket (two handles), a port or an event (one), charged to the job `a[0]` names (0: the caller's own, AC4):
/// the job handle first (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), then the job's creation policy (ACCESS_DENIED), then the charge (QUOTA).
#[inline(never)]
fn ipc_create(n: usize, a: &[u64; 6], c: &mut JobCtx<'_>) -> Reply {
    let kind = match n {
        nr::CHANNEL_CREATE => abi::deny::CHANNEL,
        nr::SOCKET_CREATE => abi::deny::SOCKET,
        nr::PORT_CREATE => abi::deny::PORT,
        nr::EVENT_CREATE => abi::deny::EVENT,
        nr::TIMER_CREATE => abi::deny::TIMER,
        nr::CLOCK_CREATE => abi::deny::CLOCK,
        // (not reached: `ledger_call_of` decodes only these as `Create`)
        _ => return fail(Status::BadSyscall),
    };
    // (IPF2: `port_create`'s flags and limit, refused before anything else is looked at)
    let limit = match n {
        nr::PORT_CREATE => match ipc::port_limit_of(a[1], a[2]) {
            Ok(l) => l,
            Err(e) => return fail(e),
        },
        // (OQ2, OD464: `socket_create`'s flags, the second argument: RIGHTS or nothing, refused before anything else is looked at)
        nr::SOCKET_CREATE if a[1] & !abi::socket_create_flags::ALL != 0 => {
            return fail(Status::InvalidArgs)
        }
        _ => 0,
    };
    let payer = match payer_admit(&c.o.objs, &c.o.handles, c.o.job, c.jobs, (a[0], kind)) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    let mut quota = ipc::Quota::new(c.jobs, payer);
    let (objs, handles) = (&mut c.o.objs, c.o.handles.table());
    let r =
        match n {
            nr::TIMER_CREATE => ipc::timer_create_in(objs, handles, &c.o.timer, &mut quota)
                .map(|t| (Some(t.0), None)),
            nr::CHANNEL_CREATE => ipc::channel_create_in(objs, handles, &mut quota)
                .map(|(x, y)| (Some(x.0), Some(y.0))),
            nr::SOCKET_CREATE => {
                let rights = a[1] & abi::socket_create_flags::RIGHTS != 0;
                ipc::socket_create_flags_in(objs, handles, &mut quota, rights)
                    .map(|(x, y)| (Some(x.0), Some(y.0)))
            }
            nr::PORT_CREATE => ipc::port_create_limit_in(objs, handles, &mut quota, limit)
                .map(|p| (Some(p.0), None)),
            nr::CLOCK_CREATE => {
                ipc::clock_create_in(objs, handles, &mut quota).map(|k| (Some(k.0), None))
            }
            _ => ipc::event_create_in(objs, handles, &mut quota).map(|e| (Some(e.0), None)),
        };
    status_reply(r)
}

/// `memory_pressure_create(resource, job)` (AC4, OD253; ORG4: over the caller's context with no `OBJ0`, as the other creations): the root resource's MANAGE right
/// (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), then the job that pays and its policy, then the object. Nothing changes on an error.
#[inline(never)]
fn ipc_pressure(a: &[u64; 6], c: &mut JobCtx<'_>) -> Reply {
    if let Err(e) = ipc::resource_of(&c.o.objs, &c.o.handles, h(a, 0)) {
        return fail(e);
    }
    let payer = match payer_admit(
        &c.o.objs,
        &c.o.handles,
        c.o.job,
        c.jobs,
        (a[1], abi::deny::PRESSURE),
    ) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    let level = c.jobs.at(|j| j.pressure_shown());
    let mut quota = ipc::Quota::new(c.jobs, payer);
    status_reply(
        ipc::pressure_object_create_in(&mut c.o.objs, c.o.handles.table(), level, &mut quota)
            .map(|x| (Some(x.0), None)),
    )
}

/// `timer_set(timer, ptr, size)` (OF1, OF2): the handle first (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without SET), then the versioned record (`abi::timer`:
/// INVALID_ARGS for a size outside it or a bad pointer, NOT_SUPPORTED for a non-zero tail past it), then its fields (INVALID_ARGS for an unknown `flags` bit or
/// clock), then the subject handle of a CPU clock. Nothing changes on an error; on success whatever armed the timer before is replaced, and its signal and count
/// are cleared, in one step. Two parts, because the first needs the caller's memory and the second the scheduler's run-queue locks, which come before the memory
/// locks in the order (OF2): [`timer_set_read`] under the memory locks, [`timer_set_apply`] with none held. The kernel runs them apart; this is both.
#[inline(never)]
fn ipc_timer_set<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let r = timer_set_read(a, c)
        .and_then(|rec| timer_set_apply(&mut c.objs, &c.handles, h(a, 0), &c.timer, rec));
    status_reply(r.map(timer_set_results))
}

/// What a `timer_set` answers: nothing, but on a clock object (CLK1) `a2` is the cancelled answer (0 or 1; `a1` is 0).
pub fn timer_set_results(cancelled: Option<bool>) -> (Option<u64>, Option<u64>) {
    match cancelled {
        Some(c) => (Some(0), Some(u64::from(c))),
        None => (None, None),
    }
}

/// `clock_set(clock, ptr, size)` (CLK1): the handle first (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without SET), then the versioned record (`abi::clock`:
/// INVALID_ARGS for a size outside it or a bad pointer, NOT_SUPPORTED for a non-zero tail past it), then its fields (INVALID_ARGS for an unknown `flags`
/// bit or a correction beyond the bound). Nothing changes on an error. This is the whole call in one section, for the host; the kernel reads the record
/// ([`clock_set_read`]), publishes, and walks the timers with a preemption point between two slices.
#[inline(never)]
fn ipc_clock_set<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let r = clock_set_read(a, c).and_then(|(offset, ppb, step)| {
        ipc::clock_set_in(
            &mut c.objs,
            &c.handles,
            h(a, 0),
            offset,
            ppb,
            step,
            c.timer.now,
        )
    });
    status_reply(r.map(|()| (None, None)))
}

/// The record of a `clock_set`, read and checked: `(offset, ppb, step)`; nothing changes.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: `read_versioned_in` returns exactly `abi::clock::BYTES` (24) bytes, read at word indices below 3, so `try_into` of eight bytes cannot fail
#[inline(never)]
pub fn clock_set_read<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
) -> Result<(i64, i64, bool), Status> {
    use abi::clock as ck;
    const _: () = assert!(ck::V1_WORDS == 3);
    ipc::clock_set_check(&c.objs, &c.handles, h(a, 0))?;
    let raw = read_versioned_in(c.aspace, &mut *c.mem, a[1], a[2], ck::MIN_BYTES, ck::BYTES)?;
    let w = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    if w(2) & !ck::FLAGS_KNOWN != 0 {
        return Err(Status::InvalidArgs);
    }
    Ok((w(0) as i64, w(1) as i64, w(2) & ck::STEP != 0))
}

/// The record of a `timer_set`, read and checked (the handle's checks and the record's: see `ipc_timer_set`); nothing changes.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: `read_versioned_in` returns exactly `abi::timer::BYTES` (48) bytes, read at word indices below 6, so the slices are inside it and `try_into` of eight bytes cannot fail
#[inline(never)]
pub fn timer_set_read<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Result<TimerRecord, Status> {
    use abi::timer as tm;
    const _: () = assert!(tm::V2_WORDS == 6);
    ipc::timer_set_check(&c.objs, &c.handles, h(a, 0))?;
    let raw = read_versioned_in(c.aspace, &mut *c.mem, a[1], a[2], tm::MIN_BYTES, tm::BYTES)?;
    let w = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    if w(4) & !tm::FLAGS_KNOWN != 0 || (w(4) != 0 && w(0) != tm::CLOCK_WALL) {
        return Err(Status::InvalidArgs);
    }
    let spec = kcore::timer::Spec {
        clock: w(0),
        deadline: w(1),
        period: w(2),
        slack: (w(3) != tm::SLACK_KEEP).then_some(w(3)),
    };
    Ok((spec, w(5), w(4) & tm::CANCEL_ON_SET != 0))
}

/// What [`timer_set_read`] returns: what is asked, the `subject` handle, and `CANCEL_ON_SET`.
pub type TimerRecord = (kcore::timer::Spec, u64, bool);

/// The arming of a `timer_set` whose record [`timer_set_read`] returned: the clock and the subject, the quota of CPU timers, the arming itself. Needs no memory
/// of the caller's; it may take the scheduler's locks.
#[inline(never)]
pub fn timer_set_apply(
    objs: &mut Kobjs,
    handles: &dyn Lookup,
    timer: Handle,
    env: &kcore::timer::Env,
    (spec, subject, cancel_on_set): TimerRecord,
) -> Result<Option<bool>, Status> {
    if spec.clock == abi::timer::CLOCK_WALL {
        return ipc::timer_set_wall_in(objs, handles, timer, env, (spec, subject, cancel_on_set))
            .map(Some);
    }
    ipc::timer_set_in(objs, handles, timer, env, (spec, subject)).map(|()| None)
}

/// The job a creating call charges, and whether its creation policy lets the call make an object of `kind` (AC4, SYSCALLS.md P5): `value` is a job handle with
/// MANAGE or 0 for `own`, the caller's job (`ipc::payer_of`: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), then the job's effective mask (`Jobs::admit`: ACCESS_DENIED).
/// Nothing is charged, reserved or made: it is the first of a call's charge checks. The [`Payer`] it returns is what the call's charges take (`ipc::Quota::new`,
/// T329), so a creating call cannot charge without it.
pub fn payer_admit(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    handles: &dyn Lookup,
    own: JobId,
    jobs: &mut dyn JobsAt,
    (value, kind): (u64, u64),
) -> Result<Payer, Status> {
    let job = ipc::payer_of(objs, handles, own, value)?;
    jobs.at(|j| j.admit(job, kind)).map_err(job_status)
}

/// A reply whose failure carries only its status (the frames of the calls stay small with a 4-byte error inside: KT13).
fn status_reply(r: Result<(Option<u64>, Option<u64>), Status>) -> Reply {
    r.map_err(|e| (e, None, None))
}

/// `socket_write` with its bytes staged (T215, T304): the same checks and write as [`socket_write`], over the ledger alone.
#[inline(never)]
fn socket_write_staged(a: &[u64; 6], c: &mut JobCtx<'_>, st: Staged) -> Result<usize, Status> {
    let flags = a[3];
    ipc::socket_write_check(&c.o.objs, &c.o.handles, h(a, 0), a[2] as usize, flags)?;
    // (OQ2: a staged `socket_writev` that carries a handle keeps it in `st.handles`, one word: the write queues it with the bytes, in one take of the pair's locks, as the unstaged one does;
    // the bytes are at least `OUTSIDE_COPY_MIN`, so the write has a place for it. A plain `socket_write` stages none)
    if let Some(w) = st.handles.first_chunk::<8>() {
        return ipc::socket_write_rights_in(
            &mut c.o.objs,
            c.o.handles.table(),
            (h(a, 0), Handle(u64::from_le_bytes(*w))),
            (&st.data, flags),
            c.jobs,
        );
    }
    ipc::socket_write_in(
        &mut c.o.objs,
        &c.o.handles,
        h(a, 0),
        &st.data,
        flags,
        c.jobs,
    )
}

/// The calls of one step on a handle that touch no ledger: a socket's shutdown, an event's signal, an object's signals, and a channel's capacity.
#[inline(never)]
fn ipc_simple(n: usize, a: &[u64; 6], c: &mut ObjCtx<'_>) -> Reply {
    // (these calls only look handles up: `reads_handles_only`, no `HT` is held)
    let (objs, handles) = (&mut c.objs, &c.handles);
    match n {
        nr::SOCKET_SHUTDOWN => ipc::socket_shutdown(objs, handles, h(a, 0), a[1])
            .map(|()| (None, None))
            .map_err(|e| (e, None, None)),
        nr::OBJECT_SIGNAL => ipc::object_signal(objs, handles, h(a, 0), a[1] as u32, a[2] as u32)
            .map(|_| (None, None))
            .map_err(|e| (e, None, None)),
        nr::OBJECT_SIGNAL_PEER => {
            ipc::object_signal_peer(objs, handles, h(a, 0), a[1] as u32, a[2] as u32)
                .map(|_| (None, None))
                .map_err(|e| (e, None, None))
        }
        nr::OBJECT_SIGNALS => ipc::signals_of(objs, handles, h(a, 0))
            .map(|s| (Some(u64::from(s)), None))
            .map_err(|e| (e, None, None)),
        // (KLIM6: this end's inbound capacity in cost bytes, READ; the figure is a full word, so there is no width to check)
        nr::CHANNEL_SET_CAPACITY => ipc::channel_set_capacity(objs, handles, h(a, 0), a[1])
            .map(|()| (None, None))
            .map_err(|e| (e, None, None)),
        // (IPK2: this end's inbound data, in pages, READ; the figure is a full word)
        nr::SOCKET_SET_CAPACITY => ipc::socket_set_capacity(objs, handles, h(a, 0), a[1], a[2])
            .map(|()| (None, None))
            .map_err(|e| (e, None, None)),
        // (T410: this end's low-water mark, READ)
        nr::SOCKET_SET_WATERMARK => ipc::socket_set_watermark(objs, handles, h(a, 0), a[1])
            .map(|()| (None, None))
            .map_err(|e| (e, None, None)),
        // (not reached: `obj_call` routes only these here)
        _ => fail(Status::BadSyscall),
    }
}

/// `port_queue` (OF3): the four payload words, `a2` to `a5`, are the packet's 32 bytes, little endian (a frame of its own: KT13).
#[inline(never)]
fn ipc_port_queue(
    a: &[u64; 6],
    objs: &mut ipc::Kobjs,
    handles: &mut kcore::handle::HandleTable,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let mut payload = [0u8; abi::port_packet::PAYLOAD_BYTES];
    for (d, w) in payload
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(a[2..6].iter())
    {
        *d = w.to_le_bytes();
    }
    ipc::port_queue_in(objs, handles, h(a, 0), a[1], payload, jobs)
}

/// A port's bind, re-arm, unbind and queue: each charges or credits a binding or a packet, and prunes (and credits) the bindings whose object has gone.
#[inline(never)]
fn ipc_port(n: usize, a: &[u64; 6], c: &mut JobCtx<'_>) -> Reply {
    let (objs, handles, jobs) = (&mut c.o.objs, c.o.handles.table(), &mut *c.jobs);
    let r = match n {
        nr::PORT_BIND => ipc::port_bind_counted_in(
            objs,
            handles,
            h(a, 0),
            h(a, 1),
            a[2],
            a[3],
            (a[4], a[5]),
            jobs,
        ),
        nr::PORT_REARM => ipc::port_rearm_in(objs, handles, h(a, 0), a[1], jobs),
        nr::PORT_UNBIND => ipc::port_unbind_in(objs, handles, h(a, 0), a[1], jobs),
        nr::PORT_QUEUE => ipc_port_queue(a, objs, handles, jobs),
        // (not reached: `ledger_call_of` decodes only these as `Port`)
        _ => Err(Status::BadSyscall),
    };
    r.map(|_| (None, None)).map_err(|e| (e, None, None))
}

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES (checked first), so nhandles * 8 is small
#[inline(never)]
fn ipc_channel_write<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    status_reply(channel_write(a, c).map(|()| (None, None)))
}

/// The bytes and the raw handle numbers of a message to write, copied in now (a staged message is a ledger call: `channel_write_staged`). A
/// frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES (checked by `channel_write`), so nhandles * 8 is small
#[inline(never)]
fn message_in<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    nbytes: usize,
    nhandles: usize,
) -> Result<(Vec<u8>, Vec<u8>), Status> {
    Ok((
        copy_from_user_in(c.aspace, &mut *c.mem, a[1], nbytes)?,
        copy_from_user_in(c.aspace, &mut *c.mem, a[3], nhandles * 8)?,
    ))
}

/// `channel_write`'s checks before anything is copied: the sizes first, as they bound everything that follows (SYSCALLS.md), then the channel
/// handle (BAD_HANDLE is the first error after the sizes, so a probe with a bad handle and a bad buffer reads BAD_HANDLE, T171). The type and
/// the rights are checked with the rest, after the copies. `(bytes, handles)`.
fn channel_write_checks(a: &[u64; 6], handles: &dyn Lookup) -> Result<(usize, usize), Status> {
    let (nbytes, nhandles) = (a[2] as usize, a[4] as usize);
    if nbytes > MAX_MSG_BYTES || nhandles > MAX_MSG_HANDLES {
        return Err(Status::TooBig);
    }
    ipc::resolve_entry(handles, h(a, 0), Rights::NONE)?;
    Ok((nbytes, nhandles))
}

/// `channel_write` with its message staged (T215, T304): the same checks and write as [`channel_write`], over the ledger alone.
#[inline(never)]
fn channel_write_staged(a: &[u64; 6], c: &mut JobCtx<'_>, st: Staged) -> Result<(), Status> {
    channel_write_checks(a, &c.o.handles)?;
    ipc::channel_write_in(
        &mut c.o.objs,
        c.o.handles.table(),
        h(a, 0),
        &st.data,
        &handle_list(&st.handles)?,
        c.jobs,
    )
    .map(|_| ())
}

fn channel_write<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Result<(), Status> {
    let (nbytes, nhandles) = channel_write_checks(a, &c.handles)?;
    let (data, raw) = message_in(a, c, nbytes, nhandles)?;
    ipc::channel_write_in(
        &mut c.objs,
        c.handles.table(),
        h(a, 0),
        &data,
        &handle_list(&raw)?,
        c.mem.ledger(),
    )
    .map(|_| ())
}

/// `channel_reply(channel, reply_id, bytes, nbytes, handles, nhandles)` (CALL2): a `channel_write`'s checks, copies and refusals, then the reply staged in the
/// record of call `reply_id` of the peer end (`ipc::channel_reply_in`); CALLER_GONE when the call is not live. The call answered is left in `c.lent`, for the
/// caller to end the lend (the revoke is the kernel's: it runs after the section).
#[inline(never)]
fn ipc_channel_reply<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    status_reply(channel_reply(a, c).map(|()| (None, None)))
}

/// [`ipc_channel_reply`]'s work: the arguments as a write's (`channel, bytes, nbytes, handles, nhandles`), the reply id apart.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES (checked first), so nhandles * 8 is small
#[inline(never)]
fn channel_reply<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Result<(), Status> {
    let w = [a[0], a[2], a[3], a[4], a[5], 0];
    let (nbytes, nhandles) = channel_write_checks(&w, &c.handles)?;
    let (data, raw) = message_in(&w, c, nbytes, nhandles)?;
    reply_send(a, c, (&data, &raw))
}

/// `channel_reply`'s send, the bytes and handle words copied in. A frame of its own (KT13).
#[inline(never)]
fn reply_send<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    (data, raw): (&[u8], &[u8]),
) -> Result<(), Status> {
    let id = a[1];
    let mut answered = None;
    let r = ipc::channel_reply_in(
        &mut c.objs,
        c.handles.table(),
        h(a, 0),
        id,
        data,
        &handle_list(raw)?,
        c.mem.ledger(),
        &mut |tid, call_no| answered = Some(kcore::ipc::CallTag { tid, call_no, id }),
    );
    c.lent = answered;
    r
}

/// `channel_reply` with its reply staged (CALL3): the same checks and send as [`channel_reply`], over the ledger alone.
#[inline(never)]
fn channel_reply_staged(a: &[u64; 6], c: &mut JobCtx<'_>, st: Staged) -> Result<(), Status> {
    let w = [a[0], a[2], a[3], a[4], a[5], 0];
    channel_write_checks(&w, &c.o.handles)?;
    let id = a[1];
    let mut answered = None;
    let r = ipc::channel_reply_in(
        &mut c.o.objs,
        c.o.handles.table(),
        h(a, 0),
        id,
        &st.data,
        &handle_list(&st.handles)?,
        c.jobs,
        &mut |tid, call_no| answered = Some(kcore::ipc::CallTag { tid, call_no, id }),
    );
    c.lent = answered;
    r
}

#[inline(never)]
fn ipc_channel_read<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    if a[5] != 0 {
        // (any flag is a peek's: the flags are checked first)
        return match peek_flags(a, c) {
            Err(e) => fail(e),
            Ok(()) => channel_peek(a, c),
        };
    }
    let (bytes_at, max_bytes, handles_at, max_handles) = (a[1], a[2] as usize, a[3], a[4] as usize);
    // A message never exceeds the limits, so larger declared buffers act as the limit.
    let (mb, mh) = (
        max_bytes.min(MAX_MSG_BYTES),
        max_handles.min(MAX_MSG_HANDLES),
    );
    read_message(
        &mut c.objs,
        c.handles.table(),
        c.aspace,
        &mut *c.mem,
        h(a, 0),
        None,
        bytes_at,
        mb,
        handles_at,
        mh,
        c.defer_out,
        (&mut c.deferred, &mut c.lent),
    )
}

/// `channel_read`'s flags (the sixth argument; IPK3): the handle first (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), then the flags, INVALID_ARGS for a bit no version defines, DUP
/// or FROM without PEEK, FROM without DUP, or a serial (the bits from `SERIAL_SHIFT` up) without FROM. Every flag is a peek's: a read with a flag is a peek. A frame of its own (KT13).
#[inline(never)]
fn peek_flags<M: PhysMem>(a: &[u64; 6], c: &Ctx<'_, M>) -> Result<(), Status> {
    ipc::channel_of(&c.objs, &c.handles, h(a, 0), Rights::READ)?;
    let f = a[5];
    let low = f & ((1 << abi::channel_read_flags::SERIAL_SHIFT) - 1);
    let serial = f >> abi::channel_read_flags::SERIAL_SHIFT;
    let peek = low & abi::channel_read_flags::PEEK != 0;
    // (OQ2: DUP duplicates the handles of the message a peek looks at: without PEEK there is nothing to leave queued, so it is refused)
    let dup = low & abi::channel_read_flags::DUP != 0;
    // (OQ4: FROM looks at the first message no read holds whose serial is at least `serial`: with PEEK and DUP)
    let from = low & abi::channel_read_flags::FROM != 0;
    if low & !abi::channel_read_flags::ALL != 0
        || (serial != 0 && !from)
        || (dup && !peek)
        || (from && (!peek || !dup))
    {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// `channel_read` with PEEK (IPK3): the front message's bytes, copied to the buffer a slice at a time with no lock held, the message left where it
/// is (`ipc::channel_peek_copy`). Returns its whole length and its handle count (`a2`; with FROM the serial of the message looked at in the bits from `SERIAL_SHIFT` up beside it); the handle
/// buffer is not touched, **unless DUP** (OQ2, OD466 (2)): then the message's handles are duplicated into the caller's table and their numbers written to the handle buffer, one word
/// for each handle of the message in order, **0 for a handle without the DUPLICATE right**; a buffer with room for fewer handles than the message has is BUFFER_TOO_SMALL
/// (`a1`, `a2` the sizes) and a table with no room for the duplicates QUOTA, nothing duplicated. The flags were checked by [`peek_flags`]. A frame of its own (KT13).
#[inline(never)]
fn channel_peek<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let dup = a[5] & abi::channel_read_flags::DUP != 0;
    // (the entries of the message's handles, copied under its end's lock into room made now: nothing is allocated there)
    let mut entries: Vec<kcore::handle::Entry> = Vec::new();
    if dup && entries.try_reserve_exact(MAX_MSG_HANDLES).is_err() {
        return fail(Status::NoMemory);
    }
    let (bytes, nh, serial) = match peek_message_copy(a, c, dup.then_some(&mut entries)) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    if dup {
        if nh > a[4] as usize {
            return Err((Status::BufferTooSmall, Some(bytes as u64), Some(nh as u64)));
        }
        if let Err(st) = peek_dup(a, c, &entries) {
            return fail(st);
        }
    }
    // (with FROM the serial of the message looked at rides beside the handle count)
    let a2 = if a[5] & abi::channel_read_flags::FROM != 0 {
        nh as u64 | (serial << abi::channel_read_flags::SERIAL_SHIFT)
    } else {
        nh as u64
    };
    Ok((Some(bytes as u64), Some(a2)))
}

/// The peek's copy of the front message's bytes to the caller's buffer, and of its entries into `dup` when it is `Some` (a frame of its own: KT13).
#[inline(never)]
fn peek_message_copy<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    dup: Option<&mut Vec<kcore::handle::Entry>>,
) -> Result<(usize, usize, u64), Status> {
    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(kcore::sockbuf::PAGE).is_err() {
        return Err(Status::NoMemory);
    }
    buf.resize(kcore::sockbuf::PAGE, 0);
    let (objs, handles, aspace, mem) = (&mut c.objs, &c.handles, &mut *c.aspace, &mut *c.mem);
    let base = a[1];
    // (the offset is the message's: a peek that begins again on another message writes it from the start of the buffer)
    let mut copy = |off: usize, bytes: &[u8]| {
        copy_to_user_in(aspace, &mut *mem, base.wrapping_add(off as u64), bytes)
    };
    // (OQ4: FROM names the first serial the peek may look at)
    let from = (a[5] & abi::channel_read_flags::FROM != 0)
        .then_some(a[5] >> abi::channel_read_flags::SERIAL_SHIFT);
    let max = a[2] as usize;
    match dup {
        Some(d) => {
            ipc::channel_peek_dup_from(objs, handles, h(a, 0), (max, from), &mut buf, &mut copy, d)
        }
        None => ipc::channel_peek_copy(objs, handles, h(a, 0), max, &mut buf, &mut copy),
    }
}

/// The duplicates of a peeked message's handles (OQ2, `channel_read` PEEK with DUP): the room first (QUOTA, NO_MEMORY: nothing duplicated), then each handle with the DUPLICATE
/// right duplicated into the table (the object's reference taken, the entry copied out of the queue untouched), then the numbers written, 0 for a handle skipped; a failed write
/// closes the duplicates. A frame of its own (KT13).
#[inline(never)]
fn peek_dup<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    entries: &[kcore::handle::Entry],
) -> Result<(), Status> {
    let need = entries
        .iter()
        .filter(|e| e.rights.contains(Rights::DUPLICATE))
        .count();
    {
        let t = c.handles.table();
        if t.room() < need {
            return Err(Status::Quota);
        }
        t.reserve(need)?;
    }
    let mut made: Vec<Handle> = Vec::new();
    made.try_reserve_exact(entries.len())
        .map_err(|_| Status::NoMemory)?;
    dup_all(c, entries, &mut made)?;
    if let Err(st) = put_handle_words(c.aspace, &mut *c.mem, a[3], &made) {
        close_dups(c, &made);
        return Err(st);
    }
    Ok(())
}

/// The duplicates of the entries that may be duplicated, in `made` (0 for the others, and for an object gone since the peek); on a failure the ones made are closed (a frame of its
/// own: KT13).
#[inline(never)]
fn dup_all<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    entries: &[kcore::handle::Entry],
    made: &mut Vec<Handle>,
) -> Result<(), Status> {
    for e in entries {
        if !e.rights.contains(Rights::DUPLICATE) {
            made.push(Handle(0));
            continue;
        }
        match ipc::socket_dup_entry(&mut c.objs, c.handles.table(), *e) {
            Ok(Some(h)) => made.push(h),
            // (an object a read took and closed since the peek looked is of nothing: skipped too)
            Ok(None) => made.push(Handle(0)),
            Err(st) => {
                close_dups(c, made);
                return Err(st);
            }
        }
    }
    Ok(())
}

/// The duplicates `peek_dup` made, closed again (its words could not be written). A frame of its own (KT13).
#[inline(never)]
fn close_dups<M: PhysMem>(c: &mut Ctx<'_, M>, made: &[Handle]) {
    for &h in made.iter().filter(|h| h.0 != 0) {
        if let Ok(e) = c.handles.table().take_back(&mut c.objs, h) {
            c.objs.release(e.obj);
        }
    }
}

/// What a commit came to (OD161): the call's reply. (A read holds what it claimed, a message or a socket's pages, until its commit, so no other read takes it: no
/// "moved" answer since IPK2.)
pub enum Committed {
    Done(Reply),
}

/// A channel read (OD161: take, copy, commit), and `channel_call`'s reply. The message is taken out of every other read's reach (held: its bytes
/// out, `ipc::channel_take`), then the destinations are checked against the *actual* message (not the declared capacity), so BUFFER_TOO_SMALL and
/// SHOULD_WAIT win over a bad pointer and a generous `max_bytes` needs no generous mapping. A small message is copied out and taken here, under the
/// caller's locks; a big one with `defer_out` is left in `deferred`, held, for the caller to copy out with no object's lock held and then commit
/// (`deferred_commit`). A check or a copy that fails takes nothing: the message stays queued, first.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_message<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &mut HandleTable,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    ch: Handle,
    reply: Option<u64>,
    bytes_at: u64,
    max_bytes: usize,
    handles_at: u64,
    max_handles: usize,
    defer_out: bool,
    (deferred, lent): (&mut Option<Deferred>, &mut Option<kcore::ipc::CallTag>),
) -> Reply {
    // (a match, not `?`: the frame keeps one copy of the held read, KT13)
    match take_message(objs, handles, ch, reply, (max_bytes, max_handles)) {
        Ok(held) => read_held(
            (objs, handles, aspace, mem),
            held,
            (bytes_at, handles_at),
            defer_out,
            (deferred, lent),
        ),
        Err(e) => Err(e),
    }
}

/// `read_message` after the take: the checks and the copy, then the end (the abort, the deferral or the finish). A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn read_held<M: PhysMem>(
    (objs, handles, aspace, mem): (
        &mut Kobjs,
        &mut HandleTable,
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn MemAccess<M>,
    ),
    held: ipc::hot::HeldRead,
    (bytes_at, handles_at): (u64, u64),
    defer_out: bool,
    (deferred, lent): (&mut Option<Deferred>, &mut Option<kcore::ipc::CallTag>),
) -> Reply {
    match read_copy(aspace, mem, (bytes_at, handles_at), &held, defer_out) {
        Err(e) => abort_read(objs, held, e),
        Ok(true) => defer_read(objs, deferred, (bytes_at, handles_at), held),
        Ok(false) => finish_channel(objs, handles, aspace, mem, held, handles_at, lent),
    }
}

/// A read whose destination check or copy failed: the message back, the status as the reply. A frame of its own (KT13).
#[inline(never)]
fn abort_read(objs: &mut Kobjs, held: ipc::hot::HeldRead, e: Status) -> Reply {
    ipc::channel_abort(objs, held);
    fail(e)
}

/// A big read left, held, for the caller to copy with no object's lock held (T215): the reply its commit will give (NO_MEMORY, nothing taken, when
/// there is no room to keep it). A frame of its own (KT13).
#[inline(never)]
fn defer_read(
    objs: &mut Kobjs,
    deferred: &mut Option<Deferred>,
    (bytes_at, handles_at): (u64, u64),
    held: ipc::hot::HeldRead,
) -> Reply {
    let (nbytes, nhandles) = (held.data().len(), held.handles());
    let Some(room) = kcore::fbox::FBox::room() else {
        return abort_read(objs, held, Status::NoMemory);
    };
    let held = room.fill_with(move || held);
    *deferred = Some(Deferred {
        bytes_at,
        handles_at,
        read: DeferredRead::Channel(held),
        iov: None,
    });
    Ok((Some(nbytes as u64), Some(nhandles as u64)))
}

/// `read_message`'s take: the message held, or the read's refusal as the call's reply. A frame of its own (KT13).
#[inline(never)]
fn take_message(
    objs: &mut Kobjs,
    handles: &HandleTable,
    ch: Handle,
    reply: Option<u64>,
    (max_bytes, max_handles): (usize, usize),
) -> Result<ipc::hot::HeldRead, ReplyErr> {
    match ipc::channel_take(objs, handles, ch, reply, max_bytes, max_handles) {
        Ok(held) => Ok(held),
        Err(ReadError::TooSmall { bytes, handles }) => Err((
            Status::BufferTooSmall,
            Some(bytes as u64),
            Some(handles as u64),
        )),
        Err(ReadError::Status(st)) => Err((st, None, None)),
    }
}

/// The checks and the copy of `read_message`, after the take: both destinations are checked against the message, then its bytes are copied out (or,
/// a big one with `defer_out`, left for the caller: `true`). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the message's handles are at most MAX_MSG_HANDLES, so handles * 8 is small
#[inline(never)]
fn read_copy<M: PhysMem>(
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (bytes_at, handles_at): (u64, u64),
    held: &ipc::hot::HeldRead,
    defer_out: bool,
) -> Result<bool, Status> {
    let nbytes = held.data().len();
    verify_writable_in(aspace, mem, bytes_at, nbytes)?;
    verify_writable_in(aspace, mem, handles_at, held.handles() * 8)?;
    if defer_out && nbytes >= OUTSIDE_COPY_MIN {
        return Ok(true);
    }
    // (both destinations were checked writable above, so the copy does not wait)
    copy_to_user_in(aspace, mem, bytes_at, held.data())?;
    Ok(false)
}

/// A held channel read's end, its bytes copied: the handles into the reader's table and their numbers written to `handles_at`, then the commit (a
/// call request's caller, for the lend after the call, in `lent`: L22). A failure takes nothing. A frame of its own (KT13).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn finish_channel<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &mut HandleTable,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    held: ipc::hot::HeldRead,
    handles_at: u64,
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Reply {
    match ipc::channel_finish_with(
        objs,
        handles,
        held,
        mem,
        |hs, mem| put_handle_words(aspace, mem, handles_at, hs),
        |mem| mem.ledger(),
    ) {
        Ok(r) => {
            *lent = r.lent;
            Ok((Some(r.data.len() as u64), Some(r.handles.len() as u64)))
        }
        Err(st) => fail(st),
    }
}

/// Write a received message's handle numbers to `at`, as 8-byte little-endian words, in copies of at most [`HANDLE_WORDS_CHUNK`] handles from a stack buffer
/// (KT13: a message carries up to `MAX_MSG_HANDLES`, 2 KiB of words, over the frame budget): nothing allocates but each copy's own page list, and a failure
/// is reported before the message is taken (the destination was checked writable first, so a later chunk does not fail in practice; the caller's buffer is
/// unspecified after an error either way).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at + done * 8 stays inside the destination, which `verify_writable_in` checked for `hs.len() * 8` bytes
fn put_handle_words<M: PhysMem>(
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    at: u64,
    hs: &[Handle],
) -> Result<(), Status> {
    let mut done = 0u64;
    for chunk in hs.chunks(HANDLE_WORDS_CHUNK) {
        done = done.saturating_add(
            handle_words_copy(aspace, mem, at.saturating_add(done), chunk)? as u64 * 8,
        );
    }
    Ok(())
}

/// The handles one copy of `put_handle_words` carries (256 bytes of stack).
const HANDLE_WORDS_CHUNK: usize = 32;

/// One chunk of `put_handle_words`, in a frame of its own (KT13): how many handles were written.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: i < n <= HANDLE_WORDS_CHUNK, so every slice is inside `words`
#[inline(never)]
fn handle_words_copy<M: PhysMem>(
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    at: u64,
    hs: &[Handle],
) -> Result<usize, Status> {
    let mut words = [0u8; HANDLE_WORDS_CHUNK * 8];
    let n = hs.len().min(HANDLE_WORDS_CHUNK);
    for (i, h) in hs.iter().take(n).enumerate() {
        words[i * 8..i * 8 + 8].copy_from_slice(&h.0.to_le_bytes());
    }
    copy_to_user_in(aspace, mem, at, &words[..n * 8])?;
    Ok(n)
}

/// The commit of a deferred socket read (a frame of its own: KT13). A read with RIGHTS (`rights`, OQ2) has the room for its handle made again here, with the table held: a
/// table that filled meanwhile (another thread of the process) is QUOTA with nothing taken (the bytes and the record go back); otherwise the record's handle is put in the table
/// in the commit, and its number is the call's third result (0 when the read took no record).
fn commit_socket(
    objs: &mut Kobjs,
    handles: &mut HandleTable,
    jobs: &mut dyn JobsAt,
    mut claim: ipc::ReadClaim,
) -> Committed {
    let n = claim.n();
    if !claim.wants_rights() {
        return match ipc::socket_commit(objs, &mut claim, jobs) {
            Ok(()) => Committed::Done(Ok((Some(n as u64), None))),
            Err(st) => Committed::Done(fail(st)),
        };
    }
    if let Err(st) = socket_room(handles, claim.takes_record()) {
        ipc::socket_abort(objs, &mut claim);
        return Committed::Done(fail(st));
    }
    match ipc::socket_commit_rights(objs, &mut claim, jobs) {
        Ok(taken) => Committed::Done(Ok((
            Some(n as u64),
            Some(sockvec::rights_handle(objs, handles, taken)),
        ))),
        Err(st) => Committed::Done(fail(st)),
    }
}

/// Room in the table for the handle of the record a deferred read is about to take, made again at the commit (QUOTA when it filled since the claim, NO_MEMORY).
fn socket_room(handles: &mut HandleTable, takes: bool) -> Result<(), Status> {
    if !takes {
        return Ok(());
    }
    if handles.room() == 0 {
        return Err(Status::Quota);
    }
    handles.reserve(1)
}

/// Copy `len` bytes of a deferred read's bytes, from offset `at`, to the caller's buffer (OD161, the copy of take, copy, commit): the caller holds
/// the address-space lock and the memory locks, no object's lock, and copies a big message in pieces. A failure takes nothing: the caller ends the
/// read with `deferred_abort` and reports the copy's status.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at + len <= d.data().len() (the slice's own bound), and bytes_at + at stays in the range verify_writable checked
pub fn deferred_copy<M: PhysMem>(
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    d: &Deferred,
    at: usize,
    len: usize,
) -> Result<(), Status> {
    if let DeferredRead::Socket(claim) = &d.read {
        // (the pages of a socket's read, a slice of one page at a time, to its one buffer or to a vector's buffers in order)
        let (mut at, mut left) = (at, len);
        let mut cur = d.iov.as_deref().map(kcore::iov::Cursor::new);
        while left > 0 {
            let part = claim.slice_from(at, left);
            if part.is_empty() {
                return Err(Status::InvalidArgs);
            }
            match cur.as_mut() {
                Some(cur) => cur.scatter(
                    at as u64,
                    part,
                    |addr, bytes| copy_to_user_in(aspace, mem, addr, bytes),
                    Status::InvalidArgs,
                )?,
                None => copy_to_user_in(aspace, mem, d.bytes_at + at as u64, part)?,
            }
            at += part.len();
            left -= part.len();
        }
        return Ok(());
    }
    let part = d
        .data()
        .get(at..at.saturating_add(len))
        .ok_or(Status::InvalidArgs)?;
    copy_to_user_in(aspace, mem, d.bytes_at + at as u64, part)
}

/// The commit of a deferred read (OD161), with the object's lock taken again after the copy: the held message is taken (its handles put in the
/// table and their numbers written out first; a failure there takes nothing), or the claimed pages unlinked.
#[allow(clippy::too_many_arguments)]
pub fn deferred_commit<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &mut HandleTable,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    d: Deferred,
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Committed {
    match d.read {
        DeferredRead::Channel(held) => Committed::Done(finish_channel(
            objs,
            handles,
            aspace,
            mem,
            held.into_inner(),
            d.handles_at,
            lent,
        )),
        DeferredRead::Socket(claim) => commit_socket(objs, handles, mem.ledger(), claim),
    }
}

/// A deferred read ended with nothing taken (its copy failed, or its caller was killed meanwhile): a held message is given back to the queue, first.
pub fn deferred_abort(objs: &mut Kobjs, d: Deferred) {
    match d.read {
        DeferredRead::Channel(held) => ipc::channel_abort(objs, held.into_inner()),
        // (the pages go back to the front of the end's queue, as they were: IPK2)
        DeferredRead::Socket(mut claim) => ipc::socket_abort(objs, &mut claim),
    }
}
