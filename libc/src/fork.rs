//! `fork` (S11-FORK, PXM0): a child that is a copy-on-write snapshot of the calling process, built from the kernel's pieces and nothing else.
//!
//! **What the parent does** (`os_fork_parent`, with the registers it was called with saved by the `fork` stub):
//! 1. refuses (`ENOSYS`) a process with a second thread (SCHED-SMP-SPEC 5.9: a snapshot cannot say what another thread was in the middle of), runs
//!    the `pthread_atfork` prepare handlers (last registered first);
//! 2. makes everything that allocates *before* the child's memory is copied: the child process (`process_create`, in the parent's own job, so the
//!    parent's limits bound it: COW2), the list of regions (`process_map_info`), the shared description page of the open files (`fd::fork_prepare`:
//!    a descriptor's offset is shared by parent and child as POSIX says), and, for every anonymous private VMO the library made (the pieces table of
//!    `mapcore`, OD220), a SNAPSHOT child of it that will be the child's own (so the child's table holds handles to the child's own VMOs);
//! 3. `process_clone_handles`: the child's handles are the parent's, at the same values (OD235 (5));
//! 4. every region of the parent but the system library's is made the child's at the same address: a piece of the C library's table by its kind
//!    (anonymous private: the child's own VMO, mapped with `process_map`; shared, anonymous or of a file, and the description page: `SHARE`; a
//!    hole: `SHARE`), any other region (the image, the heap's chunks and large runs, the stacks) with `process_clone_region`: `SNAPSHOT` when it can be written
//!    and `SHARE` when it cannot (a read-only region is the same memory for both for good, and costs nobody a copy);
//!    a mapping of a LARGE VMO (large pages, T318) has no snapshot: a shared one (`MAP_SHARED`) is cloned `SHARE` as any, a private one fails the
//!    `fork` with `ENOMEM` (the kernel's NOT_SUPPORTED for a SNAPSHOT of it; nothing is left behind, the child is torn down as for any refusal);
//!    no allocation and no free happens between the first of these and the last: the allocator's state and the memory it manages must be copied
//!    at one moment;
//! 5. starts the child's only thread with `process_start` and NO_BOOTSTRAP (OD238: the child's handle 1 is its parent's bootstrap channel, shared,
//!    not a new one) at `os_fork_child_entry`, which restores the saved registers; the parent gets the child's pid (its process koid, OD232),
//!    keeps the process handle in the table `waitpid` and `kill` use (`spawn.rs`), runs the parent handlers and returns.
//!
//! **What the child does** (`os_fork_child_main`): the kernel mapped the system library at a base of its own (`a2` of its first thread), so the first
//! act is `library::init` (until then it can make no call); then the state that names its parent is made its own (the process handle the heap and the
//! library cached, the signal channel, the pid, the children it copied, the numbers of its requests on connections it shares with its parent),
//! the pieces table is pointed at the child's own VMOs, the child handlers run, and the registers of the call are restored with 0 as the result.
//!
//! **What is shared and what is not.** Handles are the same objects (a pipe or a connection to a file server is one for both; file requests are
//! `channel_call`s that pick their own replies, `rt::fs`, `spawn.rs`), open files share their offsets (`fd.rs`), `MAP_SHARED` mappings are the same
//! pages. Everything else is copied at the moment of the call: memory, the signal handlers and mask (pending signals and alarms are not), the
//! environment, the buffers of standard I/O. **Sockets** (`socket()`) are not inherited: their state is a connection to the network stack with
//! buffers of the library's own, which cannot be in two processes, so a child has no socket descriptors (`EBADF`) and its network connection is
//! opened afresh at its first use; pipes and standard streams are handles and work. A child that outlives its parent is ended with it (the
//! parent's process handle is the one whose closing ends a created process).

use crate::errno;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use rt::abi::{child_flags, clone_mode, start_features, status::Status, vmo_flags};
use rt::sync::Mutex;
use rt::sys;

/// The registers `fork` saves: `ra`, `sp` (as the caller had it), `tp`, `gp`, `s0` to `s11`, `fs0` to `fs11`.
const CTX_WORDS: usize = 28;

// The `fork` stub saves the callee-saved registers and calls `os_fork_parent` with their address; the child's thread starts at
// `os_fork_child_entry` with that address in `a0` and the system library's base in `a2`, on a scratch stack, and leaves it as the caller of `fork`
// would see the return: the registers back, `0` in `a0`.
global_asm!(
    r#"
    .section .text.os_fork,"ax",@progbits
    .globl fork
    .type fork,@function
fork:
    addi sp, sp, -240
    sd ra, 0(sp)
    addi t0, sp, 240
    sd t0, 8(sp)
    sd tp, 16(sp)
    sd gp, 24(sp)
    sd s0, 32(sp)
    sd s1, 40(sp)
    sd s2, 48(sp)
    sd s3, 56(sp)
    sd s4, 64(sp)
    sd s5, 72(sp)
    sd s6, 80(sp)
    sd s7, 88(sp)
    sd s8, 96(sp)
    sd s9, 104(sp)
    sd s10, 112(sp)
    sd s11, 120(sp)
    fsd fs0, 128(sp)
    fsd fs1, 136(sp)
    fsd fs2, 144(sp)
    fsd fs3, 152(sp)
    fsd fs4, 160(sp)
    fsd fs5, 168(sp)
    fsd fs6, 176(sp)
    fsd fs7, 184(sp)
    fsd fs8, 192(sp)
    fsd fs9, 200(sp)
    fsd fs10, 208(sp)
    fsd fs11, 216(sp)
    mv a0, sp
    call os_fork_parent
    ld ra, 0(sp)
    addi sp, sp, 240
    ret
    .size fork, .-fork

    .globl os_fork_child_entry
    .type os_fork_child_entry,@function
os_fork_child_entry:
    ld tp, 16(a0)
    call os_fork_child_main
    ld ra, 0(a0)
    ld sp, 8(a0)
    ld gp, 24(a0)
    ld s0, 32(a0)
    ld s1, 40(a0)
    ld s2, 48(a0)
    ld s3, 56(a0)
    ld s4, 64(a0)
    ld s5, 72(a0)
    ld s6, 80(a0)
    ld s7, 88(a0)
    ld s8, 96(a0)
    ld s9, 104(a0)
    ld s10, 112(a0)
    ld s11, 120(a0)
    fld fs0, 128(a0)
    fld fs1, 136(a0)
    fld fs2, 144(a0)
    fld fs3, 152(a0)
    fld fs4, 160(a0)
    fld fs5, 168(a0)
    fld fs6, 176(a0)
    fld fs7, 184(a0)
    fld fs8, 192(a0)
    fld fs9, 200(a0)
    fld fs10, 208(a0)
    fld fs11, 216(a0)
    li a0, 0
    ret
    .size os_fork_child_entry, .-os_fork_child_entry
"#
);

extern "C" {
    fn os_fork_child_entry();
}

/// What the child reads of the plan: its pid and its parent's, and the table of the VMOs that are its own now (`(parent's handle, child's handle)`
/// pairs). Written before the memory is copied; the child's copy of the statics holds them.
static CHILD_PID: AtomicU32 = AtomicU32::new(0);
static PARENT_PID: AtomicU32 = AtomicU32::new(0);
static REMAP_PTR: AtomicUsize = AtomicUsize::new(0);
static REMAP_LEN: AtomicUsize = AtomicUsize::new(0);
/// A `fork` is being made (a handler that forks again would deadlock on the plan: refused with `EAGAIN`).
static IN_FORK: AtomicBool = AtomicBool::new(false);
/// A region the list named was gone when it was cloned (the stack of a thread that was ending): `fork` looks again.
static RETRY: AtomicBool = AtomicBool::new(false);

type Handler = Option<unsafe extern "C" fn()>;

/// The registered `pthread_atfork` handlers: prepare, parent, child.
static ATFORK: Mutex<Vec<(Handler, Handler, Handler)>> = Mutex::new(Vec::new());

/// `pthread_atfork`: handlers run around `fork`. A prepare handler runs before it in the parent (the last registered first); the parent and child
/// handlers run after, each in the process they are for (the first registered first).
#[no_mangle]
pub unsafe extern "C" fn pthread_atfork(
    prepare: Handler,
    parent: Handler,
    child: Handler,
) -> c_int {
    let mut t = ATFORK.lock();
    if t.try_reserve(1).is_err() {
        return 12;
    }
    t.push((prepare, parent, child));
    0
}

fn handlers() -> Vec<(Handler, Handler, Handler)> {
    ATFORK.lock().clone()
}

unsafe fn run(hs: impl Iterator<Item = Handler>) {
    for h in hs.flatten() {
        h();
    }
}

/// The `errno` of a refused memory call. NOT_SUPPORTED is a SNAPSHOT of a LARGE VMO (T318, OD245: a large-page mapping has no child, so a private one
/// cannot be copied: the fork has no memory for it, `ENOMEM`; a shared one is cloned `SHARE` and never gets here).
fn mem_errno(st: i32) -> c_int {
    match Status::from_code(st) {
        Some(Status::Quota)
        | Some(Status::NoMemory)
        | Some(Status::TooBig)
        | Some(Status::NotSupported) => 12,
        _ => 11,
    }
}

/// A region of the parent as `process_map_info` describes it.
#[derive(Clone, Copy)]
struct Region {
    base: u64,
    len: u64,
    perms: u64,
    ceiling: u64,
    off: u64,
}

fn regions(me: u64, out: &mut Vec<Region>) -> Result<(), c_int> {
    let (lib_lo, lib_hi) = {
        let (base, text_end) = rt::library::text();
        let data = rt::library::data_addr();
        (base as u64, (text_end.max(data + 4096)) as u64)
    };
    let mut at = 0u64;
    loop {
        // (the layout only: six words, so the kernel counts no committed pages, T208)
        let mut rec = [0u64; 8];
        let r = sys::process_map_info_raw(me, at, rec.as_mut_ptr() as usize, 48);
        if r.status != 0 {
            return Err(mem_errno(r.status));
        }
        if rec[1] == 0 {
            return Ok(());
        }
        let in_lib = rec[0] >= lib_lo && rec[0] < lib_hi;
        if !in_lib {
            if out.try_reserve(1).is_err() {
                return Err(12);
            }
            out.push(Region {
                base: rec[0],
                len: rec[1],
                perms: rec[2],
                ceiling: rec[3],
                off: rec[5],
            });
        }
        if r.a1 == 0 {
            return Ok(());
        }
        at = r.a1 as u64;
    }
}

/// The child's own VMO for the parent's `vmo`: a SNAPSHOT child of it when any of its pieces holds pages (a guard range, every piece of which has
/// none, gets a new RESERVE VMO of the same size instead: nothing is copied, nothing is charged).
fn child_vmo(vmo: u64, any_committed: bool) -> Result<u64, c_int> {
    let size = sys::vmo_size(vmo);
    if size.status != 0 {
        return Err(12);
    }
    let r = if any_committed {
        sys::vmo_create_child(vmo, 0, size.a1 as u64, 0, child_flags::SNAPSHOT)
    } else {
        sys::vmo_create_bytes(size.a1 as u64, 0, vmo_flags::RESERVE)
    };
    if r.status != 0 {
        return Err(mem_errno(r.status));
    }
    Ok(r.a1 as u64)
}

#[repr(C)]
struct Ctx([u64; CTX_WORDS]);

/// The pid the child gets: its process koid (OD232), the id `object_get_info`'s HANDLE_BASIC of the process handle gives.
fn pid_of(h: u64) -> Option<u32> {
    let r = sys::koids(h);
    (r.status == 0 && r.a1 != 0).then_some(r.a1 as u32)
}

/// The prefix of the numbers a child's requests start at on connections it shares with its parent: `0x8000 | (pid & 0x7fff)`, never 0.
fn prefix_of(pid: u32) -> u32 {
    0x8000 | (pid & 0x7fff)
}

/// Number this process's requests on connections it may share from a range of its own (the top 16 bits of the transaction id): processes with
/// neighbouring pids have different prefixes, and one with no prefix yet (a parent before its first fork) has none of the 0x8000 range.
fn adopt_prefix(pid: u32) {
    let prefix = prefix_of(pid);
    rt::fs::TXID_PREFIX.store(prefix, Ordering::Relaxed);
    crate::spawn::rebase_tx(prefix);
    crate::fd::fork_child(prefix);
}

#[no_mangle]
unsafe extern "C" fn os_fork_parent(ctx: *mut Ctx) -> c_int {
    if !crate::thread::single_threaded() {
        errno::set(38); // ENOSYS: not in a process with a second thread
        return -1;
    }
    if IN_FORK.swap(true, Ordering::SeqCst) {
        errno::set(11);
        return -1;
    }
    if rt::fs::TXID_PREFIX.load(Ordering::Relaxed) == 0 {
        adopt_prefix(crate::sig::getpid() as u32);
    }
    let hs = handlers();
    run(hs.iter().rev().map(|h| h.0));
    let mut r = fork_inner(ctx);
    // (a thread that has just ended may still have its stack in the list of regions when it is taken: the call that finds it gone fails, and a
    // second look does not)
    let mut again = 0;
    while r < 0
        && RETRY.swap(false, Ordering::SeqCst)
        && again < 20
        && crate::thread::single_threaded()
    {
        again += 1;
        sys::thread_yield();
        r = fork_inner(ctx);
    }
    run(hs.iter().map(|h| h.1));
    IN_FORK.store(false, Ordering::SeqCst);
    r
}

unsafe fn fork_inner(ctx: *mut Ctx) -> c_int {
    let Some(me) = crate::compat::my_process() else {
        errno::set(12);
        return -1;
    };
    let created = sys::process_create();
    if created.status != 0 {
        errno::set(
            if Status::from_code(created.status) == Some(Status::Quota) {
                11 // EAGAIN: the job's process limit
            } else {
                12
            },
        );
        return -1;
    }
    let child = created.a1 as u64;
    // the child is bound to the signal port before it runs, and before the memory it is a copy of is taken
    let watched = pid_of(child)
        .ok_or(11)
        .and_then(|pid| crate::spawn::adopt_child(pid as c_int, child));
    let mut made: Vec<(u64, u64)> = Vec::new();
    let built = match watched {
        Ok(_) => build(me, child, ctx, &mut made),
        Err(e) => Err(e),
    };
    match built {
        Ok(pid) => {
            // (the child holds its own handles to what it was given; ours are closed)
            for &(_, new) in &made {
                sys::handle_close(new);
            }
            let p = REMAP_PTR.swap(0, Ordering::SeqCst);
            REMAP_LEN.store(0, Ordering::SeqCst);
            if p != 0 {
                // SAFETY: the pointer and length are those `build` made of one boxed slice; they are swapped out here, so it is freed once.
                drop(alloc::boxed::Box::from_raw(
                    core::ptr::slice_from_raw_parts_mut(p as *mut (u64, u64), made.len()),
                ));
            }
            pid as c_int
        }
        Err(e) => {
            // nothing of the child is left: it never ran, and its process ends with its handle
            if let Ok((_, serial)) = watched {
                crate::spawn::forget_child(serial);
            }
            sys::process_kill(child, -1);
            sys::handle_close(child);
            for &(_, new) in &made {
                sys::handle_close(new);
            }
            let p = REMAP_PTR.swap(0, Ordering::SeqCst);
            if p != 0 {
                // SAFETY: the pointer and length are those `build` made of one boxed slice; they are swapped out here, so it is freed once.
                drop(alloc::boxed::Box::from_raw(
                    core::ptr::slice_from_raw_parts_mut(
                        p as *mut (u64, u64),
                        REMAP_LEN.swap(0, Ordering::SeqCst),
                    ),
                ));
            }
            errno::set(e);
            -1
        }
    }
}

/// Everything from the plan to the child's start; the child's pid. `made` holds the VMOs made for it (closed by the caller either way).
unsafe fn build(
    me: u64,
    child: u64,
    ctx: *mut Ctx,
    made: &mut Vec<(u64, u64)>,
) -> Result<u32, c_int> {
    let Some(pid) = pid_of(child) else {
        return Err(11);
    };
    let ppid = crate::sig::getpid() as u32;

    // ---- the plan: everything that allocates ----
    // (the list of regions is taken last: an allocation can make the heap map a new chunk or run, which the child would lack)
    crate::fd::fork_prepare()?;
    let aborted = |e: c_int| -> c_int {
        crate::fd::fork_abort();
        e
    };
    let pieces = crate::compat::pieces_for_fork();
    // the anonymous private VMOs: the child's own, one for each of the parent's handles
    let mut seen: Vec<u64> = Vec::new();
    for p in &pieces {
        if matches!(p.kind, mapcore::Kind::Anon { shared: false })
            && p.vmo != 0
            && !seen.contains(&p.vmo)
        {
            if seen.try_reserve(1).is_err() {
                return Err(aborted(12));
            }
            seen.push(p.vmo);
            let any = pieces.iter().any(|q| q.vmo == p.vmo && q.committed);
            let new = child_vmo(p.vmo, any).map_err(aborted)?;
            if made.try_reserve(1).is_err() {
                sys::handle_close(new);
                return Err(aborted(12));
            }
            made.push((p.vmo, new));
        }
    }
    let mut table: Vec<(u64, u64)> = Vec::new();
    if table.try_reserve_exact(made.len()).is_err() {
        return Err(aborted(12));
    }
    table.extend_from_slice(made);
    let table = table.into_boxed_slice();
    REMAP_LEN.store(table.len(), Ordering::SeqCst);
    REMAP_PTR.store(
        alloc::boxed::Box::into_raw(table) as *mut (u64, u64) as usize,
        Ordering::SeqCst,
    );
    CHILD_PID.store(pid, Ordering::SeqCst);
    PARENT_PID.store(ppid, Ordering::SeqCst);
    // the regions: counted, room made with some to spare, then listed (the listing allocates nothing)
    let mut regs: Vec<Region> = Vec::new();
    let mut counted = Vec::new();
    regions(me, &mut counted).map_err(aborted)?; // (a list of its own: `regions` is the one place that knows what is left out)
    if regs.try_reserve_exact(counted.len() + 32).is_err() {
        return Err(aborted(12));
    }
    drop(counted);
    regions(me, &mut regs).map_err(aborted)?;
    let find = |at: u64| {
        pieces
            .iter()
            .find(|p| (p.base as u64) <= at && at < (p.base + p.len) as u64)
    };

    // ---- from here to the child's start nothing allocates or frees ----
    let r = sys::process_clone_handles(me, child);
    if r.status != 0 {
        return Err(aborted(mem_errno(r.status)));
    }
    for g in &regs {
        let share = |why: u64| sys::process_clone_region(me, child, g.base, why);
        let r = if crate::fd::is_descriptions(g.base) {
            share(clone_mode::SHARE)
        } else if let Some(p) = find(g.base) {
            match p.kind {
                mapcore::Kind::Anon { shared: true }
                | mapcore::Kind::File { shared: true }
                | mapcore::Kind::Hole => share(clone_mode::SHARE),
                mapcore::Kind::Anon { shared: false } => {
                    let new = made
                        .iter()
                        .find(|&&(old, _)| old == p.vmo)
                        .map_or(0, |&(_, n)| n);
                    sys::process_map(child, new, g.base, g.off, g.len, g.perms)
                }
                mapcore::Kind::File { shared: false } => share(by_ceiling(g)),
            }
        } else {
            share(by_ceiling(g))
        };
        if r.status != 0 {
            RETRY.store(true, Ordering::SeqCst);
            return Err(aborted(mem_errno(r.status)));
        }
    }
    let sp = ((ctx as usize).wrapping_sub(4096) & !15) as u64;
    let r = sys::process_start_features(
        child,
        os_fork_child_entry as *const () as usize as u64,
        sp,
        0,
        ctx as u64,
        start_features::NO_BOOTSTRAP,
    );
    if r.status != 0 {
        return Err(aborted(mem_errno(r.status)));
    }
    Ok(pid)
}

/// A region nobody may write (its ceiling has no write) is the same memory for parent and child for good; any other is a copy.
fn by_ceiling(g: &Region) -> u64 {
    if g.ceiling & 2 == 0 {
        clone_mode::SHARE
    } else {
        clone_mode::SNAPSHOT
    }
}

/// The child's first code (on a scratch stack below the saved registers, with the library's base in `a2`). Returns the saved registers' address.
#[no_mangle]
unsafe extern "C" fn os_fork_child_main(ctx: *mut Ctx, _a1: usize, lib: usize) -> *mut Ctx {
    // (no call is possible until this: the copied table of entry points is the parent's library's)
    if !rt::library::init(lib) {
        // nothing can be said: no call can be made
        core::arch::asm!("unimp", options(noreturn));
    }
    IN_FORK.store(false, Ordering::SeqCst);
    let (pid, ppid) = (
        CHILD_PID.load(Ordering::SeqCst),
        PARENT_PID.load(Ordering::SeqCst),
    );
    let (p, n) = (
        REMAP_PTR.load(Ordering::SeqCst),
        REMAP_LEN.load(Ordering::SeqCst),
    );
    let remap: &[(u64, u64)] = if p == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(p as *const (u64, u64), n)
    };
    rt::heap::HEAP.after_fork();
    // (the thread control block is the parent's copy, with the parent's thread's kernel id in it)
    crate::thread::forget_tid();
    crate::compat::fork_child_fix(remap);
    // (before the pending signals are cleared: a signalfd's event is shared with the parent until this)
    crate::sig::renew_signalfds();
    crate::sig::fork_child(pid, ppid);
    crate::reactor::fork_child();
    let prefix = prefix_of(pid);
    rt::fs::TXID_PREFIX.store(prefix, Ordering::Relaxed);
    crate::spawn::fork_child(prefix);
    crate::fd::fork_child(prefix);
    crate::socket::fork_child();
    // (after the sockets are gone: what an epoll set still has is bound to a port of the child's own)
    crate::poll::fork_child();
    crate::fd::rebuild_sets();
    let hs = handlers();
    run(hs.iter().map(|h| h.2));
    ctx
}
