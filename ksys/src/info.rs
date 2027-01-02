//! `object_get_info(handle, topic, buffer, size) -> actual, avail` (AC5, P7, OD260): the one introspection call. The kernel builds the topic's
//! record (`abi::info`) under the locks the call holds, then copies the first `min(size, record)` bytes of it to the caller; `actual` is what it
//! wrote and `avail` the record's size, so a shorter buffer gets a prefix (AC3's convention in the other direction: an older program reads the
//! fields it knows).
//!
//! The order of the checks: BAD_HANDLE (handle 0 names the calling thread for the THREAD topic only), INVALID_ARGS for a topic the kernel does
//! not know, WRONG_TYPE for a topic of another kind, ACCESS_DENIED without INSPECT (HANDLE_BASIC needs no right), then the copy (a bad pointer
//! is INVALID_ARGS with nothing written, and a copy that fails reports OD161's status). Reading charges nothing (J1).

use crate::proc::{Machine, PCtx};
use abi::info;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;

use kcore::aspace::VmoRef;
use kcore::hview::Lookup;
use kcore::ipc::{self, KObj, Kobjs};
use kcore::job::{IoResource, JobId, Jobs, Resource};
use kcore::name::DisplayName;
use kcore::object::ObjId;
use kcore::pagetable::PhysMem;
use kcore::vmofam::MemAccess;

/// A live thread's scheduling state, as the machine's scheduler holds it (the THREAD topic's priorities and flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SchedReading {
    pub base: u8,
    pub effective: u8,
    pub flags: u8,
    /// The slack the thread sleeps with in the normal band, as set (nanoseconds).
    pub timer_slack: u64,
}

/// What the call reads: the caller's handles, the objects, the process table (a process's state and live
/// threads), the VMO store and the ledger, and the machine's scheduler. The kernel builds it from the process-table call's context
/// ([`object_get_info`]); a host test that has no process table gives an empty one.
pub struct InfoCtx<'a, M: PhysMem, X: Machine> {
    pub objs: Kobjs<'a>,
    pub handles: &'a dyn Lookup,
    /// The process table, for the PROCESS and THREAD topics and a process's name: `None` for a call that runs with no table (ORG4: the topics that read no process
    /// record), which sees a table with no process in it.
    pub procs: Option<&'a crate::ProcTable>,
    pub mem: &'a mut dyn MemAccess<M>,
    pub machine: &'a X,
}

/// `proc_call`'s `nr::OBJECT_GET_INFO`: [`object_get_info_in`] for the calling process.
#[inline(never)]
pub(crate) fn object_get_info<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let caller = c.procs.get(&c.me).ok_or(Status::BadState)?;
    object_get_info_in(
        a,
        &mut InfoCtx {
            objs: c.objs.reborrow(),
            handles: &caller.handles,
            procs: Some(c.procs),
            mem: &mut *c.mem,
            machine: &*c.machine,
        },
        &mut c.spaces.of(c.me),
    )
}

/// The call: `a[0]` the handle, `a[1]` the topic, `a[2]` the buffer in `aspace` (the caller's), `a[3]` its size in bytes; `(actual, avail)`. A frame
/// of its own (KT13).
#[inline(never)]
pub fn object_get_info_in<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut InfoCtx<'_, M, X>,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let (topic, buf, size) = (a[1], a[2], a[3]);
    let mut record = [0u8; info::MAX_BYTES];
    let len = build(Handle(a[0]), topic, c, &mut record)?;
    let n = usize::try_from(size).map_or(len, |s| s.min(len));
    let out = record.get(..n).ok_or(Status::InvalidArgs)?;
    kcore::usercopy::copy_to_user_in(aspace, &mut *c.mem, buf, out)?;
    Ok((Some(n as u64), Some(len as u64)))
}

/// The record `object_get_info(h, topic, ..)` would copy out, whole, put in `out`; its length. Every check of the call, no user memory (the host tests
/// that observe a job or a VMO through it, with no address space to copy to).
pub fn info_record<M: PhysMem, X: Machine>(
    h: Handle,
    topic: u64,
    c: &mut InfoCtx<'_, M, X>,
    out: &mut [u8; info::MAX_BYTES],
) -> Result<usize, Status> {
    build(h, topic, c, out)
}

/// A record being written: its words in order, little endian, into the call's buffer (in place: a record is never a value on the stack, KT13). The
/// order is the field order of the `abi::info` record; the host tests read every field back by name.
struct Words<'a> {
    out: &'a mut [u8; info::MAX_BYTES],
    at: usize,
}

impl Words<'_> {
    fn push(&mut self, v: u64) {
        let end = self.at.saturating_add(8);
        if let Some(c) = self.out.get_mut(self.at..end) {
            c.copy_from_slice(&v.to_le_bytes());
        }
        self.at = end;
    }
    fn len(&self) -> usize {
        self.at.min(info::MAX_BYTES)
    }
}

/// Put the record of `topic` for the object `h` names in `out`, and say how long it is. Every check of the call is here; nothing is written to user
/// memory and nothing is charged.
#[inline(never)]
fn build<M: PhysMem, X: Machine>(
    h: Handle,
    topic: u64,
    c: &mut InfoCtx<'_, M, X>,
    out: &mut [u8; info::MAX_BYTES],
) -> Result<usize, Status> {
    let mut w = Words { out, at: 0 };
    if topic == info::NAME {
        name_topic(h, c, &mut w)?;
        return Ok(w.len());
    }
    // (H5: handle 0 is no handle; for the THREAD topic it names the caller's own thread, the one self-reference this call has, and needs no right)
    if h.0 == 0 && topic == info::THREAD {
        current_thread(c.machine, &mut w);
        return Ok(w.len());
    }
    // (KLIM9: the machine's figures, handle 0 only, no right: nothing here belongs to an object; atomics only, no lock)
    if topic == info::MACHINE {
        if h.0 != 0 {
            return Err(Status::InvalidArgs);
        }
        w.push(c.machine.ram_pages());
        w.push(c.machine.commit_limit());
        w.push(c.machine.commit_room());
        w.push(c.machine.harts_online());
        return Ok(w.len());
    }
    // (the topics that read the memory locks' state, the VMO store and the ledger, after the others)
    match checked(h, topic, c, &mut w)? {
        Target::Done => {}
        Target::Socket(id) => socket_words(c, id, &mut w)?,
        Target::Vmo(id, obj) => vmo(id, obj, c, &mut w)?,
        Target::File(id, flags) => file(id, flags, c, &mut w)?,
        Target::Stream(st) => stream(st, c, &mut w)?,
        Target::Job(id) => job(id, c, &mut w)?,
    }
    Ok(w.len())
}

/// The handle checks of the call, in order (BAD_HANDLE, INVALID_ARGS for an unknown topic, WRONG_TYPE, ACCESS_DENIED), then the record of a topic
/// that needs only the objects and the process table. A frame of its own (KT13).
#[inline(never)]
fn checked<M: PhysMem, X: Machine>(
    h: Handle,
    topic: u64,
    c: &InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<Target, Status> {
    let (entry, (kind_fits, code)) =
        ipc::resolve_with(&c.objs, c.handles, h, None, Rights::NONE, |obj| {
            let fits = matches!(
                (topic, &*obj),
                (info::HANDLE_BASIC, _)
                    | (info::VMO, KObj::Vmo(..))
                    | (info::FILE, KObj::File(..))
                    | (info::PROCESS, KObj::Process(_))
                    | (info::THREAD, KObj::Thread(_))
                    | (info::JOB, KObj::Job(_))
                    | (info::TIMER, KObj::Timer(_))
                    | (info::CHANNEL, KObj::Channel(_))
                    | (info::SOCKET, KObj::Socket(_))
                    | (info::READ_REQUEST, KObj::ReadRequest(_))
                    | (info::STREAM, KObj::Stream(_))
            );
            (fits, obj.kind_code())
        })?;
    if topic >= info::TOPICS {
        return Err(Status::InvalidArgs);
    }
    if !kind_fits {
        return Err(Status::WrongType);
    }
    // (a read request's handle has WAIT and READ alone, as the second amendment says: its diagnostic topic is read with READ, the right to its bytes; every other topic needs INSPECT)
    let need = if topic == info::READ_REQUEST {
        Rights::READ
    } else {
        Rights::INSPECT
    };
    if topic != info::HANDLE_BASIC && !entry.rights.contains(need) {
        return Err(Status::AccessDenied);
    }
    if topic == info::HANDLE_BASIC {
        // `abi::info::HandleBasic` (the identities are read with the object's lock let go: the peer's is another object's)
        let (koid, peer_koid) = ipc::object_info(&c.objs, c.handles, h)?;
        w.push(koid);
        w.push(peer_koid);
        w.push(code);
        w.push(u64::from(entry.rights.0));
        return Ok(Target::Done);
    }
    // (the record of the topic, written under the object's lock: it reads the process table, the scheduler and the timers, no other object)
    c.objs
        .with_obj(entry.id, |obj| match obj {
            KObj::Process(p) => {
                process(p, c, w);
                Ok(Target::Done)
            }
            KObj::Thread(t) => {
                thread(t, c, w);
                Ok(Target::Done)
            }
            KObj::Timer(t) => {
                timer(t, c, w);
                Ok(Target::Done)
            }
            // (KLIM6: the end's inbound queue, kept with it: no walk)
            KObj::Channel(ch) => {
                channel_words(ch, w);
                Ok(Target::Done)
            }
            // (AVR2: the request's diagnostic record, from its atomics: the object (held by this lock) outlives the record)
            KObj::ReadRequest(r) => {
                read_request_words(r.addr, w);
                Ok(Target::Done)
            }
            // (IPK3: the end and its peer, in one take of the pair's locks, after this lock is let go: `Target::Socket`)
            KObj::Socket(_) => Ok(Target::Socket(entry.id)),
            KObj::Vmo(id, f) => Ok(Target::Vmo(*id, *f)),
            KObj::File(id, f) => Ok(Target::File(*id, *f)),
            KObj::Stream(st) => Ok(Target::Stream(*st)),
            KObj::Job(j) => Ok(Target::Job(j.id)),
            // (not reached: `kind_fits` above)
            _ => Err(Status::WrongType),
        })
        .ok_or(Status::BadHandle)?
}

/// The CHANNEL topic's words (a frame of its own: KT13).
#[inline(never)]
fn channel_words(ch: &ipc::Channel, w: &mut Words<'_>) {
    let (cost, messages, capacity) = ch.info();
    w.push(cost as u64);
    w.push(messages as u64);
    w.push(capacity as u64);
}

/// The READ_REQUEST topic's words (a frame of its own: KT13).
#[inline(never)]
fn read_request_words(addr: usize, w: &mut Words<'_>) {
    let rq = klock::waitlist::req_at(addr);
    w.push(rq.word().state());
    w.push(rq.offset);
    w.push(rq.length as u64);
    w.push(rq.cursor() as u64);
    w.push(rq.node.key().1);
}

/// The SOCKET topic's words (IPK3): the end and its peer, read in one take of the pair's locks (a frame of its own: KT13).
#[inline(never)]
fn socket_words<M: PhysMem, X: Machine>(
    c: &InfoCtx<'_, M, X>,
    id: kcore::object::ObjId,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let rec = ipc::socket_info(&c.objs, id).ok_or(Status::BadHandle)?;
    for word in rec.words() {
        w.push(word);
    }
    Ok(())
}

/// What `build` found the handle names: a record already written, or the object whose record needs the memory locks' state.
enum Target {
    Done,
    /// A socket end: its record is read from the pair.
    Socket(kcore::object::ObjId),
    /// A VMO and the object's flags (`vmo_obj`: SERVER marks the file's maker's own object).
    Vmo(VmoRef, u8),
    /// A File: the VMO and the object's flags (`file_obj`).
    File(VmoRef, u8),
    Stream(ipc::StreamObj),
    Job(JobId),
}

/// What the VMO is (STR21, `abi::info::vmo_info_flags`): each bit one field of its record, read in the section the topic already takes; the bits 32 to 39 are the seals (DSC4).
/// `obj` is the handle's object flags (the MAKER bit is the handle's, not the VMO's).
#[inline(never)]
fn vmo_flags(vmos: &kcore::aspace::Vmos, id: u64, obj: u8) -> u64 {
    use abi::info::vmo_info_flags as f;
    let flag = |on: bool, bit: u64| if on { bit } else { 0 };
    let kind = vmos.kind(id);
    flag(vmos.is_resizable(id), f::RESIZABLE)
        | flag(vmos.is_reserve(id), f::RESERVE)
        | flag(vmos.is_large(id), f::LARGE)
        | flag(vmos.is_pager(id), f::PAGER)
        | flag(vmos.is_writer_pays(id), f::WRITER_PAYS)
        | flag(vmos.granter_of(id).is_some(), f::GRANT_LIMITED)
        | flag(vmos.is_read_only(id), f::READ_ONLY)
        | flag(vmos.is_child(id), f::CHILD)
        | flag(kind == Some(kcore::aspace::VmoKind::Device), f::PHYSICAL)
        | flag(kind == Some(kcore::aspace::VmoKind::Dma), f::DMA)
        | flag(obj & ipc::vmo_obj::SERVER != 0, f::MAKER)
        // (DSC4: the seals, bits 32 to 39: what is promised about the VMO is read with what it is)
        | (u64::from(vmos.seals(id)) << f::SEALS_SHIFT)
}

/// The VMO topic (`abi::info::VmoInfo`): what the store keeps of VMO `id` (each a field of its record: no walk).
#[inline(never)]
fn vmo<M: PhysMem, X: Machine>(
    id: VmoRef,
    obj: u8,
    c: &mut InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let vmos = c.mem.fam(id).vmos;
    let pages = vmos.pages(id.id).ok_or(Status::BadHandle)?;
    w.push(pages.saturating_mul(4096));
    w.push(vmo_flags(vmos, id.id, obj));
    w.push(vmos.committed_pages(id.id).unwrap_or(0));
    // (STR18: every VMO has a content size and a time of change)
    let (content, modified) = vmos
        .file_content(id.id)
        .unwrap_or((pages.saturating_mul(4096), 0));
    w.push(content);
    w.push(modified);
    // (STR7: the holders outside the file's maker, exact as of the close that ended the last one: the counts change in that close's own section)
    let (outside, exec_out, write_out) = vmos.file_counts(id.id).unwrap_or((0, 0, 0));
    w.push(u64::from(outside));
    w.push(u64::from(exec_out));
    w.push(u64::from(write_out));
    // (STR18, item 10: the limit of the VMO's growth, where a pager allows it: what memfsd read by revoking at `TOP`)
    w.push(vmos.file_limit(id.id).unwrap_or(u64::MAX));
    Ok(())
}

/// The FILE topic (`abi::info::FileInfo`, STR20): the object's flags, and what the store keeps of the file (each a field of its record: no walk). The content size is the file's end as a read request and a mapping see it
/// (`Vmos::file_content`).
#[inline(never)]
fn file<M: PhysMem, X: Machine>(
    id: VmoRef,
    flags: u8,
    c: &mut InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let vmos = c.mem.fam(id).vmos;
    let (content, modified) = vmos.file_content(id.id).ok_or(Status::BadHandle)?;
    // (STR21: PAGER is the chain's, so a private copy of a file a user pager supplies says so too)
    w.push(
        if flags & ipc::file_obj::COPY != 0 {
            info::file_flags::COPY
        } else {
            0
        } | if vmos.pager_in_chain(id.id) {
            info::file_flags::PAGER
        } else {
            0
        },
    );
    w.push(content);
    w.push(modified);
    let (outside, exec_out, write_out) = vmos.file_counts(id.id).unwrap_or((0, 0, 0));
    w.push(u64::from(outside));
    w.push(u64::from(exec_out));
    w.push(u64::from(write_out));
    Ok(())
}

/// The STREAM topic (`abi::info::StreamInfo`): the stream's flags and seek offset and its VMO's content size, read in one section of the VMO's family, and which side it is on (STR20).
#[inline(never)]
fn stream<M: PhysMem, X: Machine>(
    st: ipc::StreamObj,
    c: &mut InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let (flags, seek, content) = c
        .mem
        .fam(st.vmo)
        .vmos
        .stream_view(st.vmo.id, st.key)
        .ok_or(Status::BadHandle)?;
    w.push(u64::from(flags));
    w.push(seek);
    w.push(content);
    w.push(if st.file {
        info::stream_side::FILE
    } else {
        info::stream_side::VMO
    });
    Ok(())
}

/// The PROCESS topic (`abi::info::ProcessInfo`): its state, its exit code once ended, and the CPU time of its ended threads (the object keeps it) and
/// of its live ones (the machine's scheduler).
#[inline(never)]
fn process<M: PhysMem, X: Machine>(p: &ipc::ProcessObj, c: &InfoCtx<'_, M, X>, w: &mut Words<'_>) {
    let rec = c.procs.and_then(|t| t.get(&p.pid));
    w.push(if p.terminated {
        info::state::ENDED
    } else if p.stopped {
        info::state::SUSPENDED
    } else if p.never_ran
        || rec.is_some_and(|r| {
            matches!(
                r.state(),
                crate::ProcState::Created | crate::ProcState::Starting
            ) || (r.state() == crate::ProcState::Dead && r.entry() == 0)
        })
    {
        info::state::NEW
    } else {
        info::state::RUNNING
    });
    w.push(if p.terminated {
        p.exit_code as i64 as u64
    } else {
        0
    });
    let live = if p.terminated {
        0
    } else {
        rec.map_or(0, |r| c.machine.live_cpu_ns(r))
    };
    // (a process with a CPU clock reports the clock's total, the figure a timer on it counts, OF2: the sum below is what the object and the live threads add up
    // to, which leaves out the time of a thread that ended before the process had an object)
    let total = if p.terminated || p.clock == 0 || p.clock == kcore::cpuclock::RELEASED {
        None
    } else {
        c.machine.process_clock_ns(p.clock)
    };
    w.push(total.unwrap_or_else(|| p.cpu_ns.saturating_add(live)));
}

/// The THREAD topic (`abi::info::ThreadInfo`) for a thread handle: its state and exit code (the object), and while it lives its CPU time and
/// priorities (the scheduler).
#[inline(never)]
fn thread<M: PhysMem, X: Machine>(t: &ipc::ThreadObj, c: &InfoCtx<'_, M, X>, w: &mut Words<'_>) {
    // (a thread the scheduler still runs: registered, and one of its process's live threads)
    let live = t.tid.filter(|tid| {
        !t.terminated
            && c.procs
                .and_then(|table| table.get(&t.pid))
                .is_some_and(|p| c.machine.thread_is_live(p, *tid))
    });
    w.push(if t.terminated {
        info::state::ENDED
    } else if t.suspended {
        info::state::SUSPENDED
    } else {
        info::state::RUNNING
    });
    w.push(if t.terminated {
        t.exit_code as i64 as u64
    } else {
        0
    });
    // (a last thread tearing its process down has left the set and is not TERMINATED yet: its final figure, not 0, HR2)
    w.push(live.map_or(t.cpu_ns, |tid| c.machine.thread_cpu_ns(tid)));
    w.push(t.tid.unwrap_or(0));
    sched(live.and_then(|tid| c.machine.thread_sched(tid)), w);
}

/// The TIMER topic (`abi::info::TimerInfo`): the deadline, period and slack, whether it is armed, and the expirations a `timer_take` would return now. Reads;
/// takes nothing (the take is a call: a read-and-clear is a mutation). The time it counts periods against is the timer's own clock's (OF2: the subject's CPU
/// time, with the scheduler's accounts brought up to date, for a CPU clock).
#[inline(never)]
fn timer<M: PhysMem, X: Machine>(t: &ipc::TimerObj, c: &InfoCtx<'_, M, X>, w: &mut Words<'_>) {
    let now = c.objs.timers.clock_time(&t.timer, c.machine.now_ns());
    let r = t.timer.reading(now);
    w.push(r.clock);
    w.push(r.deadline);
    w.push(r.period);
    w.push(r.slack);
    w.push(u64::from(r.armed));
    w.push(r.expirations);
}

/// The THREAD topic for handle 0: the calling thread, which is running.
fn current_thread<X: Machine>(m: &X, w: &mut Words<'_>) {
    let tid = m.current_tid();
    w.push(info::state::RUNNING);
    w.push(0);
    w.push(m.current_thread_cpu_ns());
    w.push(tid);
    sched(m.thread_sched(tid), w);
}

/// The THREAD topic's last four words: base priority, effective priority, flags, timer slack (0 for a thread the scheduler does not hold).
fn sched(s: Option<SchedReading>, w: &mut Words<'_>) {
    w.push(s.map_or(0, |s| u64::from(s.base)));
    w.push(s.map_or(0, |s| u64::from(s.effective)));
    w.push(s.map_or(0, |s| u64::from(s.flags)));
    w.push(s.map_or(0, |s| s.timer_slack));
}

/// The JOB topic (`abi::info::JobInfo`): every reading of the ledger, the scheduler's accounts and the machine for job `id` (a destroyed object's credit
/// is given at its destruction, LGS3, so the counts are current). Bounded: the ledger's counters, walks of the job's ancestors (the depth of the
/// job tree), and one load for the subtree's CPU time (KLIM12), whatever the number of jobs.
#[inline(never)]
fn job<M: PhysMem, X: Machine>(
    id: JobId,
    c: &mut InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let jobs = c.mem.ledger();
    let machine = c.machine;
    // (KLIM12: the subtree's CPU time is one load of the scheduler's record of the job, kept as the jobs below it charge: no look at any other job)
    let cpu = machine.job_subtree_cpu_ns(id);
    jobs.at(|jobs| job_words(jobs, id, machine, cpu, w))
}

/// `job`'s words, read under the ledger (and nothing else: OSP4 part 2).
fn job_words<X: Machine>(
    jobs: &Jobs,
    id: JobId,
    machine: &X,
    cpu: u64,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    if !jobs.exists(id) {
        return Err(Status::BadState);
    }
    for r in RESOURCES {
        resource(jobs, id, r, w);
    }
    scheduling(jobs, id, machine, cpu, w);
    w.push(jobs.region_limit(id).min(abi::limits::MAX_REGIONS as u64));
    w.push(jobs.io_usage(id, IoResource::MappedPages).unwrap_or(0));
    w.push(jobs.io_limit(id, IoResource::MappedPages));
    w.push(jobs.io_usage(id, IoResource::Vectors).unwrap_or(0));
    w.push(jobs.io_limit(id, IoResource::Vectors));
    w.push(u64::from(jobs.is_nonpaged(id)));
    w.push(u64::from(jobs.is_nonpaged_own(id)));
    w.push(own_deny(jobs, id));
    w.push(jobs.effective_deny(id));
    // (KLIM9: the limit in force and the room under it, never past the machine's commit, and the level)
    w.push(jobs.pages_in_force(id).min(machine.commit_limit()));
    w.push(jobs.pages_room(id).min(machine.commit_room()));
    w.push(jobs.depth(id));
    Ok(())
}

/// The ledger resources, in the JOB record's order.
const RESOURCES: [Resource; 8] = [
    Resource::Processes,
    Resource::Threads,
    Resource::Pages,
    Resource::Jobs,
    Resource::Objects,
    Resource::IpcBytes,
    Resource::KernelBytes,
    Resource::LargePages,
];

/// The usage and the limit of one ledger resource (a frame of its own: the usage and limits records are copied out, KT13). The kernel-bytes limit is
/// the one in force (the job's own, or the derived default).
#[inline(never)]
fn resource(jobs: &Jobs, id: JobId, r: Resource, w: &mut Words<'_>) {
    w.push(jobs.usage(id).map_or(0, |u| u.get(r)));
    w.push(jobs.limits(id).map_or(0, |l| match r {
        Resource::Processes => l.processes,
        Resource::Threads => l.threads,
        Resource::Pages => l.pages,
        Resource::Jobs => l.jobs,
        Resource::Objects => l.objects,
        Resource::IpcBytes => l.ipc_bytes,
        Resource::KernelBytes => l.effective(Resource::KernelBytes),
        Resource::LargePages => l.large_pages,
    }));
}

/// The scheduling limits, the processors, the real-time figure and the CPU time of the job and the jobs below it (a frame of its own, KT13).
#[inline(never)]
fn scheduling<X: Machine>(jobs: &Jobs, id: JobId, machine: &X, cpu: u64, w: &mut Words<'_>) {
    let s = jobs.sched(id);
    w.push(s.map_or(0, |s| u64::from(s.max_prio)));
    w.push(s.map_or(0, |s| s.rt_budget));
    w.push(s.map_or(0, |s| u64::from(s.cpu_weight)));
    w.push(machine.harts_online());
    w.push(machine.job_rt_used(id));
    w.push(cpu);
}

/// The job's own creation-policy mask (a frame of its own, KT13).
#[inline(never)]
fn own_deny(jobs: &Jobs, id: JobId) -> u64 {
    jobs.limits(id).map_or(0, |l| l.deny)
}

// ---- OF6: display names ----
//
// **A name is for display only (NM1).** Nothing in this file compares, keys or decides by a name: it copies one to the caller (the NAME topic) or replaces one
// (`object_set_name`), and `DisplayName` cannot be compared (`kcore::name`).

/// Where the display name of what a handle names is kept.
enum Named {
    /// In the record of the object `ObjId` (for a process, its own object: one name for the process, whichever of its objects the handle names).
    Obj(ObjId),
    /// In the VMO store, under the VMO's id.
    Vmo(VmoRef),
    /// In the scheduler's record of a live thread (`Machine::thread_name`); `None`: the thread has ended or is not registered, so it has no name.
    Thread(Option<kcore::sched::Tid>),
}

/// The checks of the NAME topic and of `object_set_name`, in order: BAD_HANDLE (handle 0 names the calling thread and needs no right, as for the THREAD topic),
/// WRONG_TYPE (a kind that has no name), ACCESS_DENIED (without `need`: INSPECT to read, SET_NAME to set); then where the name is kept.
#[inline(never)]
fn name_target<X: Machine>(
    handles: &dyn Lookup,
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: Option<&crate::ProcTable>,
    machine: &X,
    h: Handle,
    need: Rights,
) -> Result<Named, Status> {
    if h.0 == 0 {
        return Ok(Named::Thread(Some(machine.current_tid())));
    }
    /// What the object says, read under its lock.
    enum Seen {
        Vmo(VmoRef),
        Thread(Option<u64>),
        Process(u64),
        Other,
    }
    let (entry, (nameable, seen)) =
        ipc::resolve_with(objs, handles, h, None, Rights::NONE, |obj| {
            let seen = match obj {
                KObj::Vmo(id, _) => Seen::Vmo(*id),
                KObj::Thread(t) => Seen::Thread(t.tid.filter(|_| !t.terminated && !t.gone)),
                KObj::Process(p) => Seen::Process(p.pid),
                _ => Seen::Other,
            };
            (obj.is_nameable(), seen)
        })?;
    if !nameable {
        return Err(Status::WrongType);
    }
    if !entry.rights.contains(need) {
        return Err(Status::AccessDenied);
    }
    Ok(match seen {
        Seen::Vmo(id) => Named::Vmo(id),
        Seen::Thread(tid) => Named::Thread(tid),
        // (a process has one name though it can have two objects, the creator's and a `process_self` view: the name is the one in the process's own object
        // while the process is in the table)
        Seen::Process(pid) => Named::Obj(
            procs
                .and_then(|t| t.get(&pid))
                .and_then(|r| r.obj())
                .filter(|&o| ipc::is_kind(objs, o, abi::info::kind::PROCESS))
                .unwrap_or(entry.id),
        ),
        Seen::Other => Named::Obj(entry.id),
    })
}

/// The NAME topic (`abi::info::NameInfo`): the length, then the name's bytes zero padded to 32.
#[inline(never)]
fn name_topic<M: PhysMem, X: Machine>(
    h: Handle,
    c: &mut InfoCtx<'_, M, X>,
    w: &mut Words<'_>,
) -> Result<(), Status> {
    let target = name_target(c.handles, &c.objs, c.procs, c.machine, h, Rights::INSPECT)?;
    let name = match target {
        Named::Obj(o) => ipc::display_name_of(&c.objs, o),
        Named::Vmo(id) => c.mem.fam(id).vmos.name(id.id),
        Named::Thread(t) => t.and_then(|t| c.machine.thread_name(t)),
    }
    .unwrap_or_default();
    let rec = info::NameInfo::new(name.as_bytes()).to_bytes();
    for word in rec.as_chunks::<8>().0 {
        w.push(u64::from_le_bytes(*word));
    }
    Ok(())
}

/// What `object_set_name` reads and changes: the registry (a display name is kept in the object), the caller's handles, the process table when the call has
/// one (a process's name is the one in its own object), the VMO store (a VMO's name) and the machine (a thread's name).
pub struct NameCtx<'a, M: PhysMem, X: Machine> {
    pub objs: Kobjs<'a>,
    pub handles: &'a dyn Lookup,
    pub procs: Option<&'a crate::ProcTable>,
    pub mem: &'a mut dyn MemAccess<M>,
    pub machine: &'a mut X,
}

/// `proc_call`'s `nr::OBJECT_SET_NAME(handle, ptr, len)`: [`object_set_name_in`] for the calling process.
#[inline(never)]
pub(crate) fn object_set_name<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let caller = c.procs.get(&c.me).ok_or(Status::BadState)?;
    object_set_name_in(
        a,
        &mut NameCtx {
            objs: c.objs.reborrow(),
            handles: &caller.handles,
            procs: Some(c.procs),
            mem: &mut *c.mem,
            machine: &mut *c.machine,
        },
        &mut c.spaces.of(c.me),
    )
}

/// `object_set_name(handle, ptr, len)`: replace the display name of the object `handle` names with the `len` bytes at `ptr` of `aspace` (the caller's), whole and
/// atomically. The order of the checks: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no SET_NAME), INVALID_ARGS (`len` over 32, a bad pointer, or a name with a
/// control character or that is not UTF-8), then BAD_STATE (a thread that has ended). A refusal changes nothing. **For display only (NM1).**
#[inline(never)]
pub fn object_set_name_in<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut NameCtx<'_, M, X>,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let target = name_target(
        c.handles,
        &c.objs,
        c.procs,
        &*c.machine,
        Handle(a[0]),
        Rights::SET_NAME,
    )?;
    let len = usize::try_from(a[2])
        .ok()
        .filter(|&n| n <= abi::name::MAX_BYTES)
        .ok_or(Status::InvalidArgs)?;
    let name = name_from_user(c, aspace, a[1], len)?;
    store_name(c, target, name)
}

/// The `len` bytes at `ptr` of the caller's memory as a name: INVALID_ARGS for a bad pointer or a name the kernel refuses (a frame of its own, KT13).
#[inline(never)]
fn name_from_user<M: PhysMem, X: Machine>(
    c: &mut NameCtx<'_, M, X>,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    ptr: u64,
    len: usize,
) -> Result<DisplayName, Status> {
    let bytes = kcore::usercopy::copy_from_user_in(aspace, &mut *c.mem, ptr, len)?;
    DisplayName::new(&bytes).map_err(|_| Status::InvalidArgs)
}

/// Write `name` where `target` keeps it (a frame of its own, KT13): `BAD_STATE` for a thread that has ended or a VMO that is gone, NO_MEMORY when a VMO's name cell
/// cannot be made (the old name stays).
#[inline(never)]
fn store_name<M: PhysMem, X: Machine>(
    c: &mut NameCtx<'_, M, X>,
    target: Named,
    name: DisplayName,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let done = match target {
        Named::Obj(o) => ipc::set_display_name(&mut c.objs, o, name),
        Named::Vmo(id) => c.mem.fam(id).vmos.set_name(id.id, name)?,
        Named::Thread(t) => t.is_some_and(|t| c.machine.set_thread_name(t, name)),
    };
    if done {
        Ok((None, None))
    } else {
        Err(Status::BadState)
    }
}
