//! Entering and leaving user mode: the trap from U-mode, the syscall dispatcher and the user console.

use super::*;

/// The token to install for `p` on this hart (interrupts off; no lock: the tag is the cell's atomic word and the sets take their writers one at a
/// time, OLF2): a tag of an older generation names an ASID that may be
/// another space's now, so the space takes a fresh one first, and this hart flushes everything if it has not since the generation turned
/// (TLB1 per generation, L18).
pub(super) fn install_token_of(asids: &kcore::asid::Asids, p: &Process) -> u64 {
    // (the tag is the cell's word: a stale one is replaced, and a hart that replaced it first wins)
    let old = p.aspace.tag();
    let mut tag = old;
    if asids.refresh(&mut tag) {
        tag = p.aspace.replace_tag(old, tag);
    }
    let me = crate::percpu::this();
    // (T312, T205 item 3: the tag's ASID is in the space's set **before** the `satp` write too, so that a flush by ASID names the one this hart caches under, also
    // when a refresh left another hart on the old one; the old one stays until every hart that ran the space has flushed since)
    // (OD158 (1), TLB2: this hart is in the space's `ran_on` **before** it writes `satp` with the space's root, so an unmapper that reads the set after it
    // changed the table either sees the bit, or this hart's walks see the change; both callers install the token this returns, `activate_current` and
    // `user_thread_main` through `enter_token`. And **before** the ASID is noted (OLF2: nothing serialises this with another hart's install and prune),
    // so that a prune that does not see this hart's bit either finds the ASID current, and keeps it, or has its swap fail: `AsidSet`)
    p.aspace.ran_on().note(me.index.load(Ordering::Relaxed));
    p.aspace.asids().note(tag);
    if tag.gen > me.asid_seen.load(Ordering::Relaxed)
        && !cfg!(feature = "fault-asid-reuse-no-flush")
    {
        crate::arch::tlb_flush_all();
        me.asid_seen.store(tag.gen, Ordering::Relaxed);
    }
    if p.aspace.asids().has_old() {
        // (the old ASIDs are dead once every online hart that ran the space has flushed for a newer generation: `HartGen`)
        let ran = p.aspace.ran_on();
        p.aspace
            .asids()
            .prune(|gen| crate::smp::flushed_beyond(ran, gen));
    }
    crate::arch::aspace_token_asid(p.aspace.root(), tag.asid)
}

/// Register writes (`thread_write_state`) that were left for this thread while it was parked: applied here, by the thread to its own frame (the
/// `&mut` this function was given, so no one else ever writes it). Only a frame from user mode.
fn apply_pending_regs(frame: &mut crate::trap::TrapFrame) {
    // (OSP7, TTB3: one load of the thread's **own** flag, as the lock-free return reads it: no other thread's pending write slows this return, and the take is
    // under the thread's own lock, no object lock)
    if !thread::regs_owed_own() {
        return;
    }
    let pending = thread::own_part().and_then(|p| p.lock().take_pending_regs());
    let Some(p) = pending else {
        return;
    };
    let user = frame.is_from_user();
    if let Some(g) = p.general {
        if user {
            frame.set_general(&g);
        }
        // (the box goes back for the next write, WN8)
        if let Some(part) = thread::own_part() {
            part.lock().regs_spare = Some(g);
        }
    }
    if !user {
        return; // (a kernel frame: nothing was written for it)
    }
    crate::fp::apply_written(thread::current(), frame, p.fp, p.vec);
}

/// KSC2 (K6): this hart is about to return to user mode with the calling thread, of process `pid` whose address-space cell is `cell` (`None`: no such
/// process). Publish the process (`cur_pid`) and its cell (`cur_as`, which the quiet paths read the attention word through), read the process's attention
/// word and keep it as `attention_seen`, **before** the caller reads the process's marks (`kcore::attention::enter` has the protocol and its rules). With
/// interrupts off and no lock needed (OLF2), on the hart the thread will return on: a thread that slept after this (a parked one) publishes again where it wakes.
pub(super) fn publish_running(
    pid: u64,
    cell: Option<(
        &alloc::sync::Arc<klock::aslock::AsCell>,
        &klock::htcell::HtCell,
    )>,
) {
    let me = crate::percpu::this();
    match cell {
        Some((c, ht)) => {
            me.cur_as
                .store(alloc::sync::Arc::as_ptr(c).cast_mut(), Ordering::Release);
            // (OSP4 part 3: the process's handle table beside its space, for the hot calls; the same lifetime, `user::hot`)
            me.cur_ht.store(
                (ht as *const klock::htcell::HtCell).cast_mut(),
                Ordering::Release,
            );
            kcore::attention::enter(&me.cur_pid, &me.attention_seen, pid, c.attention());
        }
        None => {
            me.cur_as.store(core::ptr::null_mut(), Ordering::Release);
            me.cur_ht.store(core::ptr::null_mut(), Ordering::Release);
            me.cur_pid.store(0, Ordering::SeqCst);
            me.attention_seen.store(0, Ordering::SeqCst);
        }
    }
}

/// The running process's attention word through the hart's `cur_as` (KSC2), with the value this hart saw; `None` when the hart has no process.
fn running_word() -> Option<(&'static kcore::attention::Word, u64)> {
    let me = crate::percpu::this();
    let cell = me.cur_as.load(Ordering::Acquire);
    if cell.is_null() {
        return None;
    }
    // SAFETY: a trap from user mode that has not slept since (the callers' contract: `syscall_entry_epoch` is not asked after a quiet `futex_wait`), so this hart runs a thread of the process `cur_as` names (`publish_running` wrote it at the thread's last return to
    // user mode, with interrupts off); the cell lives while a thread of its process does, and this one is. The reference does not outlive the trap.
    let cell = unsafe { &*cell };
    Some((cell.attention(), me.attention_seen.load(Ordering::SeqCst)))
}

/// Does call `n` settle the calling process's handle table when it ends? The calls that make no handle have none of their own to settle: a settle by one would take a lock
/// and `HT` for another thread's unsettled insert, which that thread's own call settles when it ends. Used by the full path and the hot path alike.
pub(super) fn call_settles(n: usize) -> bool {
    !matches!(
        n,
        abi::syscall::FUTEX_WAIT
            | abi::syscall::THREAD_YIELD
            | abi::syscall::THREAD_SUSPEND
            | abi::syscall::THREAD_RESUME
            | abi::syscall::THREAD_INTERRUPT
    )
}

/// The record a call that makes no handle passes in place of its process's: one that is never unsettled, so its end-of-call settle is the two loads and out.
static NO_GROWTH: kcore::handle::Growth = kcore::handle::Growth::new();

/// `running_growth` for call `n`: the calls that settle nothing (`call_settles`) get a record that is never unsettled, so the hot path's end-of-call settle takes no lock
/// for them (the stack frame of `hot_syscall_inner` has no room for a flag of its own).
#[inline(always)]
pub(super) fn growth_for(frame: &crate::trap::TrapFrame) -> Option<&'static kcore::handle::Growth> {
    if call_settles(frame.arg(17) as usize) {
        running_growth()
    } else {
        Some(&NO_GROWTH)
    }
}

/// The running process's handle-table growth record through the hart's `cur_as` (KSC4); `None` when the hart has no process. Read at the start of a call, before anything
/// in it can sleep: the record is the process's own, not the hart's, so it stays valid for the call wherever the thread runs after.
pub(super) fn running_growth() -> Option<&'static kcore::handle::Growth> {
    let cell = crate::percpu::this().cur_as.load(Ordering::Acquire);
    if cell.is_null() {
        return None;
    }
    // SAFETY: as `running_word`: a trap from user mode, so this hart runs a thread of the process `cur_as` names, and the cell (with the record it owns) lives while a
    // thread of its process does, and this one is. The reference is not kept past the call.
    let cell = unsafe { &*cell };
    Some(&**cell.handle_growth())
}

/// Make the calling thread's process the current address space, just before returning to
/// user mode. Needed because the hart's address space belongs to whichever user thread last ran:
/// threads of different processes are switched between, and the kernel half is shared so
/// kernel code runs under any of them, but returning to user mode must use *this* one.
///
/// **With no lock in the steady state (OD316, OSP7):** the thread has not been switched since this hart published its process for it (`cur_pid` still
/// names the thread's process: a switch clears it), so the value of the process's attention word the hart saw then is the thread's own; if the word has
/// not moved since, nothing was marked (no kill, stop or suspend) and the marks this hart read then were clear, no thread has register writes left for
/// it, and the thread's own record (`thread::user_binding`) gives its space, tag and token: `activate_quick`. Anything else (a mark, a thread switched
/// since, a tag of an older generation, a thread's first return) takes the slow way below, which reads the process in an epoch read section, with no lock (OLF2).
pub fn activate_current(frame: &mut crate::trap::TrapFrame) {
    if activate_quick((0, 0)) {
        return;
    }
    SLOW_RETURNS.fetch_add(1, Ordering::Relaxed);
    activate_current_slow(frame);
}

/// The return to user mode of a trap that holds no lock (OD316, OSP7: a syscall's full tail, a tick, an inter-hart or device interrupt, a hot call's full
/// return): the switch a wake or a tick asked for, made with no lock (the thread may come back on another hart: the return is that hart's), then the
/// thread's space (`activate_current`, with no lock in the steady state) and the heap's safe point (`heap::service`, its own locks). Interrupts off. The
/// wakes a call made were made as it ended (`call::call_end`), so none is owed here.
pub fn return_tail(frame: &mut crate::trap::TrapFrame) {
    return_tail_after(frame, || {});
}

/// `return_tail` for a trap that switches first (`switch`: a tick's, an inter-hart or device interrupt's, a yield's or a wake's switch, a hot call's
/// full tail): what the hart published for the thread is read before `switch` runs, so that the return after it is the quick one too (OSP7 review
/// finding 5).
pub fn return_tail_after(frame: &mut crate::trap::TrapFrame, switch: impl FnOnce()) {
    // (what this hart published for the thread before a switch: a switch clears `cur_pid`, and the thread, back on this hart or another, still returns
    // with no lock when its process's word has not moved since this value, as a quiet sleep's return does. A failed quiet return withdraws the
    // publication, `activate_current_quiet`, so a published `cur_pid` always goes with a value of its process read after it)
    let before = {
        let me = crate::percpu::this();
        (
            me.cur_pid.load(Ordering::Relaxed),
            me.attention_seen.load(Ordering::SeqCst),
        )
    };
    // (LA1: the tail is a path of its own in the lock census; the tag it replaced comes back at the end)
    let tagged = crate::census::enter(crate::census::path::RETURN_TAIL);
    switch();
    // (ODV1: the trap's exit to user mode holds no lock: a wake this hart owes a deferred-work worker is made here)
    crate::deferred::kick_owed();
    thread::preempt_point();
    if !activate_quick(before) {
        // (a wake or a tick may have asked for a switch after the preemption point above: it is taken here, and the thread that comes back goes the
        // slow way again; OSP7 re-review)
        loop {
            SLOW_RETURNS.fetch_add(1, Ordering::Relaxed);
            activate_current_slow(frame);
            if !thread::need_resched_pending() {
                break;
            }
            thread::preempt_point();
        }
    }
    crate::heap::service();
    crate::census::set_path(tagged);
}

/// The returns to user mode that took `activate_current`'s slow way, since boot: `debug_stat` 344.
pub static SLOW_RETURNS: AtomicU64 = AtomicU64::new(0);

/// The `futex_wait`s that slept on the quiet path (`futex_wait_quiet` got as far as the sleep) since boot: `debug_stat` 358 (TTB3: the suite's
/// `an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart` asserts its sleeper was on it).
pub static QUIET_FUTEX_SLEEPS: AtomicU64 = AtomicU64::new(0);

/// `activate_current` with no lock: true when the thread is back in its own space and may return (see `activate_current`). Interrupts off (the trap's
/// return). False: nothing was changed but the hart's published process (the slow way publishes it again).
///
/// `before` is what the hart had published (`cur_pid`, `attention_seen`) before a switch the caller made (`return_tail`), `(0, 0)` for none: when the
/// switch cleared `cur_pid` (the thread ran elsewhere, or other threads ran here) and `before` names the thread's process, the comparison is with
/// that value, which this thread's own last return read (a value of its process, read after its publication: the hot tail's `cx.seen` rule).
fn activate_quick(before: (u64, u64)) -> bool {
    let me = crate::percpu::this();
    if thread::regs_owed_own() {
        return false;
    }
    let pid = me.cur_pid.load(Ordering::Relaxed);
    let (pid, seen) = if pid != 0 {
        // (the value this hart read when it published the process for this thread: `publish_running` or `activate_current_quiet`; both stored it
        // with `cur_pid`, and a switch since would have cleared `cur_pid`)
        (pid, me.attention_seen.load(Ordering::SeqCst))
    } else {
        before
    };
    if pid == 0 {
        return false;
    }
    match thread::user_binding() {
        Some(b) if b.pid == pid => {}
        _ => return false,
    }
    activate_current_quiet(seen)
}

/// `activate_current`'s slow way: the marks, the register writes and the token, with **no lock** (OLF2).
fn activate_current_slow(frame: &mut crate::trap::TrapFrame) {
    // (ORG5: the slow return is the trap's own work, on the census path `return_tail` wherever it runs; the tag is put back at the end)
    let was = crate::census::enter_off(crate::census::path::RETURN_TAIL);
    activate_current_slow_in(frame);
    crate::census::set_path_off(was);
}

/// `activate_current_slow`'s body, on the path `return_tail`: **one region with interrupts off and no switch point** but the park, after which it starts
/// again from the publication of the process (a switch between the publication and the install would return this thread with the hart's published
/// process, table and attention value another thread's).
fn activate_current_slow_in(frame: &mut crate::trap::TrapFrame) {
    irq::off(|| {
        // A process that was killed while its thread was not running dies here, at the point
        // where it would otherwise return to user mode. (KSC2: the process is published and its attention word read there, before the marks, in the
        // same pass: `publish_running`)
        park_while_stopped();
        apply_pending_regs(frame);
        install_own_space();
    });
}

/// Install the calling thread's address space with a token of the current generation, and record what its next returns use with no look at the process
/// (interrupts off; no lock). The process is found by the thread's own part, its header read in an epoch read section that ends before `satp` is
/// written: the cell lives while this thread does. A tag another thread of the process refreshes after this one read it is caught by the generation
/// check of the next quick return (P19 of LA6).
#[inline(never)]
fn install_own_space() {
    let Some(part) = thread::own_part() else {
        return;
    };
    let pid = part.pid();
    let token = super::with_process(pid, |p| {
        let lib = p.libsys();
        let me = crate::percpu::this();
        me.cur_lib_start.store(lib.text_start, Ordering::Relaxed);
        me.cur_lib_end.store(lib.text_end, Ordering::Relaxed);
        // (a tag of an older generation names an ASID that may be another space's now: take a fresh one before this space is installed,
        // and flush this hart if it has not since the generation turned (TLB1 per generation, L18))
        let token = install_token_of(&super::shared().asids, p);
        let tag = p.aspace.tag();
        // (what the next return of this thread can use with no look at the process: `activate_current_quiet`; written only when the thread or its tag
        // is not what this hart wrote last: the common syscall returns to the same thread under the same tag and writes nothing)
        let tid = thread::current() as u64;
        let key = (tag.gen << 16) | u64::from(tag.asid);
        if me.bound_tid.load(Ordering::Relaxed) != tid
            || me.bound_tag.load(Ordering::Relaxed) != key
        {
            thread::bind_user(thread::UserBinding {
                pid,
                tag,
                token,
                aspace: alloc::sync::Arc::as_ptr(&p.aspace) as usize,
                handles: &*p.handles as *const klock::htcell::HtCell as usize,
                lib: (lib.text_start, lib.text_end),
            });
            me.bound_tid.store(tid, Ordering::Relaxed);
            me.bound_tag.store(key, Ordering::Relaxed);
        }
        token
    });
    if let Some(token) = token {
        if crate::percpu::this()
            .active_aspace
            .swap(token, Ordering::SeqCst)
            != token
            || crate::arch::aspace_current() != token
        {
            // SAFETY: `token` names a live process root (the calling thread's own process) whose upper half is the kernel's, with an ASID from the
            // allocator (never 0) of the current generation as this hart read it (`install_token_of` refreshed it and flushed this hart if the
            // generation had turned just above).
            // No flush: translations are tagged with the ASID (L18).
            unsafe { crate::arch::aspace_install_noflush(token) };
        }
    }
}

/// The return to user mode of a thread that slept in a quiet call and wakes with nothing to look at (L19): `seen` is the value of the process's attention word the call
/// started under, and if it has not moved the process has not been marked killed or stopped, and none of its threads suspended, since. The
/// thread's process, tag and token come from its own record (written by the full path), the tag must be of the allocator's current generation (a
/// stale one needs a fresh ASID: the full path), and this hart flushes if it has not since the generation turned, exactly as `install_token_of`
/// does. False: nothing was changed but the hart's published process (harmless: the full path publishes it again), and the caller takes the full path.
pub fn activate_current_quiet(seen: u64) -> bool {
    let me = crate::percpu::this();
    let Some(b) = thread::user_binding() else {
        return false;
    };
    // SAFETY: `b.aspace` is the address of the `AsCell` of this thread's process, made by the full path under the thread's own process (as `cur_as`
    // below): the cell lives while a thread of the process does, and this thread is one.
    let cell = unsafe { &*(b.aspace as *const klock::aslock::AsCell) };
    // (KSC2: this hart publishes the process, then compares the process's word with the one the call began under; a kill, stop or suspend marked since
    // moved it, and one that moves it after this finds the hart published and kicks it: `kcore::attention::quiet_return`)
    if !kcore::attention::quiet_return(&me.cur_pid, b.pid, cell.attention(), seen) {
        // (OSP7 review finding 1: the hart is published for the process beside an `attention_seen` that is not a value of it read after this
        // publication; a later return must not compare with it, so the publication is withdrawn: the slow way publishes again)
        kcore::attention::leave(&me.cur_pid);
        return false;
    }
    // (T312 review: a hart that has not run the space takes the full path, which notes the tag into the space's ASID set and `ran_on` together. A
    // hart already in `ran_on` has an `asid_seen` no newer than this tag's generation, so the prune of an old ASID waits for it. OSP7 review finding
    // 3: a hart new to the space is not let through on the set's current entry, which a roll and a prune can overtake between the check and the note)
    if b.tag.gen != asid_generation() || !cell.ran_on().contains(me.index.load(Ordering::Relaxed)) {
        kcore::attention::leave(&me.cur_pid);
        return false;
    }
    if b.tag.gen > me.asid_seen.load(Ordering::Relaxed)
        && !cfg!(feature = "fault-asid-reuse-no-flush")
    {
        crate::arch::tlb_flush_all();
        me.asid_seen.store(b.tag.gen, Ordering::Relaxed);
    }
    // (OD158 (1), TLB2: in the space's `ran_on` before `satp` is written, as `install_token_of` does for the full path)
    cell.ran_on().note(me.index.load(Ordering::Relaxed));
    me.attention_seen.store(seen, Ordering::SeqCst);
    me.cur_lib_start.store(b.lib.0, Ordering::Relaxed);
    me.cur_lib_end.store(b.lib.1, Ordering::Relaxed);
    me.cur_as
        .store(b.aspace as *mut klock::aslock::AsCell, Ordering::Release);
    me.cur_ht
        .store(b.handles as *mut klock::htcell::HtCell, Ordering::Release);
    if me.active_aspace.swap(b.token, Ordering::SeqCst) != b.token
        || crate::arch::aspace_current() != b.token
    {
        // SAFETY: `b.token` was made by the full path for this thread's process: a live root whose upper half is the kernel's, with an ASID of the
        // generation just checked to be the current one. No flush: translations are tagged with the ASID (L18).
        unsafe { crate::arch::aspace_install_noflush(b.token) };
    }
    true
}

/// The allocator's generation, for a return to user mode that holds no lock (L19): set once at boot, when the user state is made.
static ASID_GEN: core::sync::atomic::AtomicPtr<AtomicU64> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Publish the allocator's generation cell (once, at boot; the cell lives for ever).
pub(super) fn publish_asid_generation(cell: alloc::sync::Arc<AtomicU64>) {
    ASID_GEN.store(
        alloc::sync::Arc::into_raw(cell).cast_mut(),
        Ordering::Release,
    );
}

fn asid_generation() -> u64 {
    let p = ASID_GEN.load(Ordering::Acquire);
    if p.is_null() {
        return 0;
    }
    // SAFETY: `publish_asid_generation` leaked an `Arc` (never freed), so the cell is alive for the rest of the run.
    unsafe { (*p).load(Ordering::Acquire) }
}

/// Resolve the VMO handle `h` of the calling thread with `need` (P1, Q-b12, OMM3): the caller's table looked up with **no lock** in one epoch read section (the
/// registry's slot cells, OD276), interrupts off for its length. The call is linearised here: a close that completed before the lookup answers BAD_HANDLE, one
/// that completes after does not stop the call (a VMO's id is never valid again once it is gone: the copy answers BAD_HANDLE then). A File is no VMO: WRONG_TYPE (STR20).
#[inline(never)]
fn vmo_resolve(
    cx: &mut super::call::CallCx,
    h: u64,
    need: Rights,
) -> Result<kcore::aspace::VmoRef, ReplyErr> {
    let (objs, caller) = cx.split();
    let was = crate::irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        ipc::vmo_of(objs.registry_for_call(), caller.handles, Handle(h), need)
    };
    crate::irq::restore(was);
    r.map_err(|e| (e, None, None))
}

/// `vmo_resolve` with no right required, and the handle's rights (for `vmo_commit`, whose right depends on the VMO's kind: `ksys::commit_right`).
#[inline(never)]
fn vmo_resolve_rights(
    cx: &mut super::call::CallCx,
    h: u64,
) -> Result<(kcore::aspace::VmoRef, Rights), ReplyErr> {
    let (objs, caller) = cx.split();
    let was = crate::irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        ksys::vmo_and_rights(&objs, caller.handles, Handle(h))
    };
    crate::irq::restore(was);
    r.map_err(|e| (e, None, None))
}

/// The address space of the process this hart is running, for the copies that need only it (the same cell `page_fault_quiet` uses).
fn current_space() -> Option<&'static klock::aslock::AsCell> {
    // (the calling thread's own record, not the hart's `cur_as`: the thread may have been switched out since it entered the call, and the hart then
    // names whichever process last returned to user mode on it; KT14 found this)
    let cell = thread::user_binding()?.aspace as *const klock::aslock::AsCell;
    if cell.is_null() {
        return None;
    }
    // SAFETY: the binding is the calling thread's own, written when its process's space was installed for it; the cell's `Arc` lives as long as the process,
    // which is torn down only when its last thread has gone, so it is alive for as long as the caller runs on this thread (the cell is only used inside the syscall).
    Some(unsafe { &*cell })
}

/// The bytes one chunk of a big copy moves under one hold of the address-space and memory locks (T206 L4; 3.10: 16 KiB).
pub(super) const COPY_CHUNK: usize = 16 * 1024;

/// `copy_from_user` of `len` bytes in `COPY_CHUNK` pieces: the address-space lock and the memory locks are taken and let go per piece, with an interrupts
/// window between (T206), so no hold is proportional to the length. The destination is reserved first; any failure (a bad pointer, no memory, a page a
/// pager owes, a sibling that unmapped the buffer between pieces) returns `None`, and the caller's own copy under the lock reports the error as always.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done < len, so len - done and done + n (n <= len - done) cannot overflow
pub(super) fn copy_in_chunked(
    cell: &klock::aslock::AsCell,
    ptr: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    // (a buffer for this call alone, as long as the user asked: OD227 point 7)
    crate::heap::transient(|| out.try_reserve_exact(len)).ok()?;
    let mut done = 0usize;
    while done < len {
        let n = COPY_CHUNK.min(len - done);
        {
            let _as = cell.lock();
            // (a local session: a pager need this copy meets stays with it and goes with it, the slot left as it was)
            let mut mem = crate::vmofam::Session::local();
            let r = copy_from_user_in(cell.held_mut(), &mut mem, ptr.checked_add(done as u64)?, n);
            drop(mem);
            out.extend_from_slice(&r.ok()?);
        }
        done += n;
        if done < len {
            crate::irq::window();
        }
    }
    Some(out)
}

/// `copy_in_chunked` appended to `out`, which has room for `len` bytes already: allocates nothing (a socket page's block, IPK2). False on any failure (as
/// `copy_in_chunked`'s `None`), with `out` as it was.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done < len, so len - done and done + n (n <= len - done) cannot overflow
pub(super) fn copy_in_append(
    cell: &klock::aslock::AsCell,
    ptr: u64,
    len: usize,
    out: &mut Vec<u8>,
) -> bool {
    let start = out.len();
    let mut done = 0usize;
    while done < len {
        let n = COPY_CHUNK.min(len - done);
        let Some(at) = ptr.checked_add(done as u64) else {
            out.truncate(start);
            return false;
        };
        let ok = {
            let _as = cell.lock();
            let mut mem = crate::vmofam::Session::local();
            let r =
                kcore::usercopy::copy_from_user_append_in(cell.held_mut(), &mut mem, at, n, out);
            drop(mem);
            r.is_ok()
        };
        if !ok {
            out.truncate(start);
            return false;
        }
        done += n;
        if done < len {
            crate::irq::window();
        }
    }
    true
}

/// The copy-in of a big `channel_write` or `socket_write`, before any object's lock is taken (T215): the bytes come under the caller's address-space lock and the
/// memory locks only. Any failure (a bad pointer, no memory, a page a pager owes) returns `None`, and the call then does its own copy under the lock, in
/// the order SYSCALLS.md gives its errors, and reports the same error it always did.
#[inline(never)]
fn stage_in(n: usize, a: [u64; 6]) -> Option<ksys::Staged> {
    // (a `channel_reply`'s arguments are a write's after its reply id: `channel, id, bytes, nbytes, handles, nhandles`)
    let a = if n == nr::CHANNEL_REPLY {
        [a[0], a[2], a[3], a[4], a[5], 0]
    } else {
        a
    };
    let (len, hlen) = match n {
        nr::SOCKET_WRITE => (a[2] as usize, 0),
        nr::CHANNEL_WRITE | nr::CHANNEL_REPLY => (a[2] as usize, a[4] as usize),
        _ => return None,
    };
    let limit = if n == nr::SOCKET_WRITE {
        abi::limits::SOCKET_IO_MAX
    } else {
        MAX_MSG_BYTES
    };
    if len < ksys::OUTSIDE_COPY_MIN || len > limit || hlen > MAX_MSG_HANDLES {
        return None;
    }
    let cell = current_space()?;
    let data = copy_in_chunked(cell, a[1], len)?;
    let handles = if hlen == 0 {
        Vec::new()
    } else {
        copy_in_chunked(cell, a[3], hlen.saturating_mul(8))?
    };
    Some(ksys::Staged { data, handles })
}

/// The copy-in of a big `socket_writev` (IPK3), before any object's lock is taken: the record and the vector are read (once), and the joined bytes are gathered
/// from the buffers as `stage_in` copies a plain write's. `Some((flags, total, bytes))` when the vector is well formed and holds `OUTSIDE_COPY_MIN` bytes or more;
/// anything else (a bad record or vector, a copy that fails, a small write) is `None`, and the call does its own gathering in the order SYSCALLS.md gives its
/// errors. A staged vector is then the ledger's `socket_write` of the joined bytes, with the handle it carries (a3, one word in `Staged::handles`) kept beside them for the write to queue
/// (`dispatch_free`, `stage_call`).
#[inline(never)]
fn stage_vec_in(a: [u64; 6]) -> Option<(u64, usize, ksys::Staged)> {
    let cell = current_space()?;
    let (flags, iov, total) = stage_vec_record(cell, a)?;
    if total < ksys::OUTSIDE_COPY_MIN {
        return None;
    }
    let mut data: Vec<u8> = Vec::new();
    crate::heap::transient(|| data.try_reserve_exact(total)).ok()?;
    let mut cur = kcore::iov::Cursor::new(&iov);
    if !cur.gather(0, total, &mut data, |addr, k, out| {
        copy_in_append(cell, addr, k, out)
    }) {
        return None;
    }
    // (OQ2: a write that carries a handle (`a3`) is staged with it: the handle word rides in `handles` (a plain write's are none), and the staged write queues it with the bytes)
    let mut handles: Vec<u8> = Vec::new();
    if a[3] != 0 {
        crate::heap::transient(|| handles.try_reserve_exact(8)).ok()?;
        handles.extend_from_slice(&a[3].to_le_bytes());
    }
    Some((flags, total, ksys::Staged { data, handles }))
}

/// The record and the vector of a `socket_writev`, copied in once and checked: the flags, the buffers and their total (`None`: anything the call itself reports in its order).
#[inline(never)]
fn stage_vec_record(
    cell: &klock::aslock::AsCell,
    a: [u64; 6],
) -> Option<(u64, Vec<kcore::iov::Iov>, usize)> {
    use abi::socket_vec as sv;
    if a[2] != sv::ARGS_BYTES as u64 {
        return None;
    }
    let rec = copy_in_chunked(cell, a[1], sv::ARGS_BYTES)?;
    let args = kcore::iov::parse_args(&rec, a[2]).ok()?;
    let mut iov: Vec<kcore::iov::Iov> = Vec::new();
    crate::heap::transient(|| iov.try_reserve_exact(args.count)).ok()?;
    if args.count == 0 {
        return None;
    }
    let raw = copy_in_chunked(cell, args.iov, args.count.saturating_mul(sv::IOV_BYTES))?;
    let total = kcore::iov::parse_iov(&raw, abi::limits::SOCKET_IO_MAX, &mut iov).ok()?;
    Some((args.flags, iov, total))
}

/// The copy-in of a big `channel_call` request (T215), before the object lock is taken: the record is read, and if the request carries `OUTSIDE_COPY_MIN` bytes or
/// more its bytes and handle words are copied under the caller's address-space lock and the memory locks only. Any failure returns `None` and the call copies for
/// itself under the lock, so its errors and their order are unchanged.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the record is CHANNEL_CALL_ARGS_BYTES (56) long and the offsets read are below it; nhandles <= MAX_MSG_HANDLES was checked, so nhandles * 8 is small
pub(super) fn stage_call_in(a: [u64; 6]) -> Option<ksys::Staged> {
    let cell = current_space()?;
    let rec = copy_in_chunked(cell, a[1], abi::CHANNEL_CALL_ARGS_BYTES)?;
    let le64 = |at: usize| u64::from_le_bytes(rec[at..at + 8].try_into().unwrap_or([0; 8]));
    let le32 = |at: usize| u32::from_le_bytes(rec[at..at + 4].try_into().unwrap_or([0; 4]));
    let (req_bytes, req_handles) = (le64(0), le64(8));
    let (nbytes, nhandles) = (le32(16) as usize, le32(20) as usize);
    if !(ksys::OUTSIDE_COPY_MIN..=MAX_MSG_BYTES).contains(&nbytes) || nhandles > MAX_MSG_HANDLES {
        return None;
    }
    let data = copy_in_chunked(cell, req_bytes, nbytes)?;
    let handles = if nhandles == 0 {
        Vec::new()
    } else {
        copy_in_chunked(cell, req_handles, nhandles * 8)?
    };
    Some(ksys::Staged { data, handles })
}

/// The copy of a big `channel_read`, `socket_read` or `channel_call` reply (T215, OD161: take, copy, commit): the call took the message (held: its
/// bytes out, every other read skips it) or claimed the bytes, and checked the destinations against them, and nothing has been taken: the copy runs
/// here under the caller's address-space lock and the memory locks only, then the commit (`commit_free`) takes exactly what was copied. A copy that
/// fails takes nothing and reports its status. In `COPY_CHUNK` pieces with an interrupts window between them (T206). The pager-need slot is put back as it was,
/// except after a copy that stopped for a page a pager owes: then the need stays for the remake loop (`need_restart`; or `channel_call`'s reply wait) to wait on.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at < len in the loop, n <= len - at, so at + n <= len
fn copy_deferred(d: &ksys::Deferred) -> Result<(), Status> {
    let Some(cell) = current_space() else {
        return Err(Status::BadState);
    };
    let mut at = 0usize;
    let len = d.len();
    while at < len {
        let n = COPY_CHUNK.min(len - at);
        {
            let _as = cell.lock();
            let mut mem = crate::vmofam::Session::local();
            let done = ksys::deferred_copy(cell.held_mut(), &mut mem, d, at, n);
            // (a copy that stopped for a page a pager owes leaves its need in the slot, for `need_restart`; any other leaves the slot as it was)
            if done == Err(ksys::refuse()) {
                if let Some(need) = mem.take_need() {
                    drop(mem);
                    crate::vmofam::put_need(need);
                }
            }
            done?;
        }
        at += n;
        if at < len {
            crate::irq::window();
        }
    }
    Ok(())
}

/// `vmo_read` and `vmo_write` (T215, OMM3): the handle looked up with no lock (`vmo_resolve`), the copy under the caller's address-space lock and the memory
/// locks only, and no `OBJ0` anywhere. The pager-need slot is saved and put back as the quiet fault does.
#[inline(never)]
fn vmo_rw_call(cx: &mut super::call::CallCx, writing: bool, a: [u64; 6]) -> Reply {
    let need = if writing { Rights::WRITE } else { Rights::READ };
    let id = vmo_resolve(cx, a[0], need)?;
    let job = cx.job;
    let (r, pager) = vmo_rw_locked(writing, (id, job), cx.aspace(), a);
    put_need_back(pager);
    r
}

/// `vmo_read_result(request, buffer, capacity) -> outcome, actual` (AVR2): a look at the request's state (its `OBJ`; **the handle is resolved there, once**), the room for the bytes
/// made with no lock held, the bytes copied into the room a piece at a time (the request's `OBJ` retaken for each, with interrupts off for a piece alone, KW1), and the copy to the
/// buffer under the caller's address-space lock (nothing is taken: a buffer that fails changes nothing).
#[inline(never)]
fn vmo_read_result_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    read_result_in(cx, a)
        .map(|(outcome, n)| (Some(outcome), Some(n as u64)))
        .map_err(|e| (e, None, None))
}

/// The steps of [`vmo_read_result_call`]. A frame of its own (KT13).
#[inline(never)]
fn read_result_in(cx: &mut super::call::CallCx, a: [u64; 6]) -> Result<(u64, usize), Status> {
    let (obj, outcome, len) = read_result_look(cx, a)?;
    if len == 0 {
        return Ok((outcome, 0));
    }
    let (bytes, n) = read_result_pieces(cx, obj, len)?;
    let out = bytes.get(..n).ok_or(Status::BadState)?;
    let (r, pager) = read_result_copy(cx.aspace(), a[1], out);
    // (a copy that met a page a pager has not supplied or a range a REPLACE holds leaves its need, which `need_restart` waits for; the result is read again)
    put_need_back(pager);
    r?;
    Ok((outcome, n))
}

/// The bytes of `vmo_read_result`, copied into room made with no lock held, a piece at a time: the room and the count read. A frame of its own (KT13).
#[inline(never)]
fn read_result_pieces(
    cx: &mut super::call::CallCx,
    obj: kcore::object::ObjId,
    len: usize,
) -> Result<(Vec<u8>, usize), Status> {
    let mut bytes = ksys::aread::result_room(len)?;
    let mut n = 0usize;
    while n < len {
        let end = n.saturating_add(ksys::aread::RESULT_CHUNK).min(len);
        let piece = bytes.get_mut(n..end).ok_or(Status::BadState)?;
        let got = read_result_piece(cx, obj, (n, len), piece)?;
        n = n.saturating_add(got);
        if got == 0 {
            break;
        }
    }
    Ok((bytes, n))
}

/// The first look of `vmo_read_result`, under the request's `OBJ` alone (interrupts off, a pin on the epoch): the object, the state and the length. A frame of its own (KT13).
#[inline(never)]
fn read_result_look(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
) -> Result<(kcore::object::ObjId, u64, usize), Status> {
    let (objs, caller) = cx.split();
    let was = crate::irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        ksys::aread::result_look(objs.registry_for_call(), caller.handles, Handle(a[0]), a[2])
    };
    crate::irq::restore(was);
    r
}

/// One piece of the copy of `vmo_read_result`: the request's `OBJ` alone for the piece (interrupts off, a pin on the epoch), no handle looked up. A frame of its own (KT13).
#[inline(never)]
fn read_result_piece(
    cx: &mut super::call::CallCx,
    obj: kcore::object::ObjId,
    at: (usize, usize),
    out: &mut [u8],
) -> Result<usize, Status> {
    let (objs, _) = cx.split();
    let was = crate::irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        ksys::aread::result_piece(objs.registry_for_call(), obj, at, out)
    };
    crate::irq::restore(was);
    r
}

/// The copy of `vmo_read_result`, under the caller's address-space lock. A frame of its own (KT13).
#[inline(never)]
fn read_result_copy(
    aspace: &alloc::sync::Arc<klock::aslock::AsCell>,
    buf: u64,
    bytes: &[u8],
) -> (Result<(), Status>, Option<kcore::aspace::PagerNeed>) {
    let _as = klock::aslock::AsCell::hold(aspace);
    let mut mem = crate::vmofam::Session::local();
    let r = ksys::aread::copy_out((aspace.held_mut(), &mut mem), buf, bytes);
    (r, mem.take_need())
}

/// The copy of `vmo_rw_call`, under the caller's address-space lock and the memory locks: its reply, and the pager need it met (the slot itself is left
/// as it was found).
#[inline(never)]
fn vmo_rw_locked(
    writing: bool,
    (id, job): (kcore::aspace::VmoRef, kcore::job::JobId),
    aspace: &alloc::sync::Arc<klock::aslock::AsCell>,
    a: [u64; 6],
) -> (Reply, Option<kcore::aspace::PagerNeed>) {
    let _as = klock::aslock::AsCell::hold(aspace);
    let mut mem = crate::vmofam::Session::local();
    let r = ksys::vmo_rw_resolved(writing, aspace.held_mut(), &mut mem, (id, job), a);
    (r, mem.take_need())
}

/// A pager need a call met with no big lock, put back in the slot under it (`need_restart` reads it).
#[inline(never)]
fn put_need_back(pager: Option<kcore::aspace::PagerNeed>) {
    if let Some(need) = pager {
        crate::vmofam::put_need(need);
    }
}

/// The thread (its id plus one, 0: none) whose next `vmo_commit` answers NO_MEMORY before it does anything (`debug_stat` 375, test kernels: the suite's
/// `memory_calls_take_no_global_lock` sees the call's reclaim pass and retry land on the census path `reclaim_pass`).
static COMMIT_NO_MEMORY: AtomicU64 = AtomicU64::new(0);
/// The thread (plus one) whose `vmo_commit` the forced refusal of `debug_stat` 375 refused last: its refusal does not help the drain (`help_after_refusal`).
static FORCED_REFUSAL: AtomicU64 = AtomicU64::new(0);

/// `vmo_commit` (T215, OMM3): the handle looked up with no lock, the zeroing of up to `MAX_COMMIT_PAGES` pages under the memory locks only.
#[inline(never)]
fn vmo_commit_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    if COMMIT_NO_MEMORY.load(Ordering::Relaxed) != 0
        && COMMIT_NO_MEMORY
            .compare_exchange(
                (thread::current() as u64).wrapping_add(1),
                0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    {
        FORCED_REFUSAL.store(
            (thread::current() as u64).wrapping_add(1),
            Ordering::Relaxed,
        );
        return fail(Status::NoMemory);
    }
    // (the right it needs depends on the VMO's kind, which the store knows: checked under the memory locks, `ksys::commit_right`)
    let (id, rights) = vmo_resolve_rights(cx, a[0])?;
    let (r, pager) = vmo_commit_locked(id, rights, a[1], a[2]);
    put_need_back(pager);
    r
}

/// The zeroing of `vmo_commit_call`, under the memory locks: its reply and the pager need it met.
#[inline(never)]
fn vmo_commit_locked(
    id: kcore::aspace::VmoRef,
    rights: Rights,
    offset: u64,
    len: u64,
) -> (Reply, Option<kcore::aspace::PagerNeed>) {
    let mut mem = crate::vmofam::Session::local();
    let r = ksys::vmo_commit_resolved(&mut mem, id, rights, offset, len);
    (r, mem.take_need())
}

/// `debug_stat` 380: the pinned probe thread (a frame of its own, KT13; `debug_stat_view` has checked the handle). A release kernel answers 0 and does
/// nothing.
#[inline(never)]
fn pin_probe(a: [u64; 6]) -> u64 {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    let done = match (usize::try_from(a[2]), a[3]) {
        (Ok(h), 1) => thread::start_pin_probe(h),
        (_, 0) => thread::end_pin_probe(),
        _ => false,
    };
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    let done = {
        let _ = a;
        false
    };
    u64::from(done)
}

/// `debug_stat` 320 to 328, 366 and 367 (KSC6, ORG1), in a frame of their own: the collector's counters (`collector::stat`), over the registry alone (ORG4: the
/// selectors are atomics, read with no lock), and 327, which on test kernels and the release-suite kernel sets the object cap to `a[2]` unless that is below the
/// live and promised objects and answers the cap it replaced (`a[2]` = 0 reads it; a compare-and-swap loop on the cap, P26). `None` for any other selector.
#[inline(never)]
fn collector_stat_of(reg: &kcore::object::Registry<ipc::KObj>, a: [u64; 6]) -> Option<u64> {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if a[1] == 327 {
        return Some(reg.set_cap_checked(a[2] as usize) as u64);
    }
    // (AVR6) 399: take free frames until `a[2]` are left (0: until none can be had; the frames are the kernel's, held until 400), answers the frames held; 400: give
    // every held frame back, answers how many. Test kernels and the release-suite kernel only: the suite's swap tests need a machine with no free frame, which a user
    // program cannot make (the commit is refused before the frames run out, `user_memory_is_refused_before_the_kernel_runs_dry`)
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if a[1] == 399 {
        return Some(crate::kmem::hold_frames(a[2]));
    }
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if a[1] == 400 {
        return Some(crate::kmem::release_held_frames());
    }
    // (KLIM15) 390 to 392: the channel ends alive, those with their maps' floor, those with room kept for the kernel's messages
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if (390..=392).contains(&a[1]) {
        return Some(ipc::channel_floor_stat(reg, a[1]));
    }
    super::collector::stat(reg, a[1])
}

/// `debug_stat` 280 to 286 (T320): the memory-pressure level, below. `debug_stat` 233 to 240 (T255) and 251 to 257 (T271): the kernel's own charge against the commit and the heap. 233: the times frames became
/// tight (`kmem::FRAMES_TIGHT`); 234: the heap's charges the commit refused at an allocation (an allocation that lacked headroom and charged
/// what it lacked itself, OD227); 235: the heap's headroom top-ups it cut short (OD225); 236: the kernel's reserve (frames outside the commit,
/// `ledger::reserve`); 237: the kernel's own charge for the heap (`Own::Heap`), in frames; 238: the heap's ordinary charged headroom, in frames; 239: the
/// frames the heap holds (slabs and runs); 240: the class-N reserve in frames (OD223: the leaf's floor before what the heap drew; class R is
/// refused below it). 251 and 252: the slab refills served inline from the frame caches and the leaf allocator, and the small allocations no
/// slab could serve (refused). 253 and 254: the heap's frames drawn from the class-N reserve now, and the most at once since boot. 255: the
/// largest heap request since boot, in bytes; 256: the runs of order `a2` asked for since boot (requests above the slabs' largest class). 257:
/// the bytes of the early-boot arena used (its high-water mark). 258 (OD228): the heap's headroom kept for promised index leaves, in frames (238 is
/// the rest, the ordinary headroom); 259: the bytes of index promised to the VMOs and not yet built; 260 and 261: the frames taken for promised
/// builds and those of them paid as such.
/// 264 to 269 (T311): the entries of the ledger's gate by page faults' sections since boot (264) and the charges they made (265: none, OD224 Q2(a)); the waits
/// at the ledger's gate by the memory sections and `kmem::jobs` (266) and those in faults' sections (267); the waits for `FRAME` by the memory sections'
/// frame operations and holds (268) and those in faults' sections (269). A frame of its own (KT13). Memory locks after the objects' locks, as every
/// call takes them.
#[inline(never)]
fn commit_stat(which: u64, a2: u64) -> Option<u64> {
    Some(match which {
        233 => kmem::tight_rises(),
        234 => crate::heap::refusals().0,
        235 => crate::heap::refusals().1,
        236 => crate::ledger::reserve(),
        237 => kmem::jobs().jobs().own(kcore::job::Own::Heap),
        238 => crate::heap::headroom() as u64,
        239 => crate::heap::frames_held() as u64,
        240 => kmem::class_n_reserve(),
        407 => kmem::leaf_free_count() as u64,
        408 => kmem::leaf_largest_order_plus_one(),
        251 => crate::heap::inline_stats().0,
        252 => crate::heap::inline_stats().1,
        253 => crate::heap::drawn().0,
        254 => crate::heap::drawn().1,
        255 => crate::heap::run_stats(0).0,
        256 => crate::heap::run_stats(a2).1,
        257 => crate::heap::arena_stats().0 as u64,
        258 => crate::heap::promised() as u64,
        259 => crate::vmofam::promised_bytes(),
        260 => kcore::pagemap::promised_bytes_built(),
        261 => crate::heap::promise_takes().0,
        262 => crate::heap::promise_takes().1,
        263 => crate::heap::promise_slack(),
        264 => crate::vmofam::fault_ledger_stats().0,
        265 => crate::vmofam::fault_ledger_stats().1,
        266 => kmem::lock_waits().0,
        267 => kmem::lock_waits().1,
        268 => kmem::lock_waits().2,
        269 => kmem::lock_waits().3,
        // 280 to 286 (T320, OD236 (4)): the memory-pressure level (0 NORMAL, 1 LOW, 2 CRITICAL), its marks (pages of available memory: LOW is entered
        // below 281 and left at 282, CRITICAL entered below 283 and left at 284), the available memory it is computed from (the smaller of the free commit and
        // the leaf's free frames above the reserve; all ones before the ledger has set them), and the times the level has changed. One load each, no lock.
        280 => crate::ledger::PRESSURE.level() as u64,
        281 => crate::ledger::PRESSURE.thresholds().low_enter,
        282 => crate::ledger::PRESSURE.thresholds().low_exit,
        283 => crate::ledger::PRESSURE.thresholds().critical_enter,
        284 => crate::ledger::PRESSURE.thresholds().critical_exit,
        285 => crate::ledger::PRESSURE.available(),
        286 => crate::ledger::PRESSURE.changes(),
        // 332 (T343, OD308): the memory a commit can still be given, as it is refused: the smaller of the commit room and the free frames above the reserve, with no
        // allowance for the kernel heap's headroom (285, the level's input, takes the heap's headroom at its target)
        332 => crate::ledger::PRESSURE.commit_available(),
        // 287 to 291 (T321, OD251): the reclaim of clean pages of pagers' VMOs: the pages dropped since boot, the refaults of pages the aging took the
        // accessed flag from (the Svade fault a later use takes), the pages the sweep aged, the reclaim passes begun (a refused commit's, the idle loop's), and
        // the victims kept because a mapping showed them used. One load each, no lock.
        287 => kcore::reclaim::dropped(),
        288 => kcore::reclaim::refaults(),
        289 => kcore::reclaim::aged(),
        290 => kcore::reclaim::passes(),
        291 => kcore::reclaim::kept(),
        // 292 to 299 (T324, OD254): swap: the pages written out and acknowledged, read back, written-out pages given up (touched, moved, or a failed write), reads
        // that failed, the slots in use (pages on swap and writes in flight), the pages on swap by a count of every family's index, the writes in flight, and J6's
        // swap identity: the slots in use less the pages on swap and the writes in flight (0 at rest; a reading made while pages move may be off by those)
        292 => kcore::swap::counts().0,
        293 => kcore::swap::counts().1,
        294 => kcore::swap::counts().2,
        295 => kcore::swap::counts().3,
        296 => crate::kmem::jobs().jobs().swap_used(),
        297 => crate::ledger::swap_pages(),
        // (LGS2) the takes of `HEAP` inside the heap's account paths since boot, over every hart: 0
        354 => crate::heap::acct_takes(),
        // (LGS3, OD342) the takes of job `a2`'s own lock (class `JOB`, instance the job's index; the root job is 0) since boot
        355 => kmem::job_lock_takes(usize::try_from(a2).unwrap_or(usize::MAX)),
        // (TTB3) the futex waits that slept on the quiet path since boot, over every hart (every build)
        358 => QUIET_FUTEX_SLEEPS.load(Ordering::Relaxed),
        // (IPF3) the `SHARED` futex waits that slept on the quiet path and the `SHARED` quiet wakes that woke someone, since boot, over every hart (every build)
        381 | 382 | 411 | 412 => futex_stat(which),
        // (T349) the frames the ledger's audits have found held by dying mappings alone since boot (every build)
        383 => crate::ledger::held_seen(),
        // (TTB3) the entries of `suspend_blocks` that found the thread's stop flag set
        359 => super::lifecycle::SUSPEND_BLOCKS_FLAGGED.load(Ordering::Relaxed),
        // (ODV1) the device worker: 360 items newly queued, 361 items run, 362 completion waits made by `iodomain_create`, 363 one while its queue is not empty or an item runs
        360..=365 => crate::deferred::stat(which)?,
        // (ORG3) the lifts the starvation bound made of the collector thread
        368 => super::collector::starve_lifts(),
        // (ORG3) how long the work had waited at the last of them, in ns; 369: stops (`a[2]` = 1) or restores (0) the debug kernel's own watchdog tick on every hart, so that
        // a test of the starvation bound's timer arm is not served by it (answers the old setting; no effect on a release kernel)
        370 => super::collector::starve_lag(),
        369 => crate::thread::set_watchdog_tick_off(a2 != 0),
        _ => return None,
    })
}

/// `debug_stat` 381 and 382 (`quiet_shared`), 411 (the largest of the harts' longest walks of a futex bucket's list of key heads) and 412 (the threads asleep in the futex table now,
/// test kernels and the release-suite kernel only; NR10). A frame of its own (KT13).
#[inline(never)]
fn futex_stat(which: u64) -> u64 {
    if which == 381 || which == 382 {
        return quiet_shared(which == 382);
    }
    if which == 412 {
        return if cfg!(any(not(feature = "release"), feature = "release-suite")) {
            super::futex_sleepers() as u64
        } else {
            0
        };
    }
    (0..crate::percpu::count())
        .map(|i| {
            u64::from(
                crate::percpu::hart(i)
                    .futex_walk_max
                    .load(Ordering::Relaxed),
            )
        })
        .max()
        .unwrap_or(0)
}

/// `debug_stat` 381 (`wakes` false) and 382 (IPF3). A frame of its own (KT13).
#[inline(never)]
fn quiet_shared(wakes: bool) -> u64 {
    (0..crate::percpu::count())
        .map(|i| {
            let h = crate::percpu::hart(i);
            let n = if wakes {
                &h.quiet_shared_wakes
            } else {
                &h.quiet_shared_sleeps
            };
            n.load(Ordering::Relaxed)
        })
        .sum()
}

/// `debug_stat` 376 to 378 (OMM4): the drain pending, its units begun, the memory worker's items run. A frame of its own (KT13).
#[inline(never)]
fn drain_stat(which: u64) -> u64 {
    match which {
        376 => u64::from(kcore::aspace::DRAIN_PENDING.load(Ordering::Acquire)),
        377 => crate::vmofam::drain_units(),
        _ => crate::deferred::memory_ran(),
    }
}

/// `debug_stat`'s counter (the handle was checked): the families' (`family_stat`), else the rest (`debug_stat_value`). A frame of its own (KT13).
#[inline(never)]
fn stat_value(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> u64 {
    // (T324: 298 the swap writes in flight, 299 J6's swap identity, both read from the object state)
    match a[1] {
        298 => return kcore::swap::writes_all(),
        299 => return crate::ledger::swap_balance(),
        _ => {}
    }
    family_stat(objs, p, a)
        .or_else(|| process_stat(objs, p, a))
        .unwrap_or_else(|| debug_stat_value(objs, p, a))
}

/// `debug_stat` 271 to 274: see the match below. `debug_stat` 270 (T261 PR 2, OD158 (5)): the process id the kernel keeps the process behind the caller's process handle `a2` under: the key of the
/// process table whose record names that very object, as the kernel reports it (all ones for a handle that is not a process's, or a process that is gone
/// or whose record names another object). The suite compares it with HANDLE_BASIC's koid of the handle: a process id is the process object's koid
/// (KERNEL-V1-SPEC 3.3). `None` for any other selector. A frame of its own (KT13).
#[inline(never)]
fn process_stat(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Option<u64> {
    // 271 to 274 (T261 PR 3, OD158 (1), TLB2: `ran_on`): the harts that have run the caller's own address space (a bit per hart index), the harts fenced in all
    // by the shootdowns made for it, the harts the last of them reached (a bit per index) and the harts that are online now. A test reads them around
    // one call to see that a shootdown reaches the harts the space ran on and not the others. A set is a word per 64 harts (OD279): `a[2]` is the word wanted
    // (0, the harts 0 to 63, when the caller passes nothing), and a word past the machine's harts answers 0.
    let word = a[2] as usize;
    match a[1] {
        271 => return Some(p.aspace.ran_on().peek_word(word)),
        272 => return Some(p.aspace.ran_on().fenced()),
        273 => return Some(p.aspace.ran_on().last_reached_word(word)),
        274 => return Some(crate::smp::online_word(word)),
        // 275 to 279 (T312): the flush steps made for the caller's space: ranges, whole ASIDs, whole TLBs, the pages the ranges named in all, and the ASIDs
        // the space may be cached under now
        275 => return Some(p.aspace.ran_on().steps().0),
        276 => return Some(p.aspace.ran_on().steps().1),
        277 => return Some(p.aspace.ran_on().steps().2),
        278 => return Some(p.aspace.ran_on().steps().3),
        279 => return Some(p.aspace.asids().peek().asids().len() as u64),
        _ => {}
    }
    if a[1] != 270 {
        return None;
    }
    Some(
        ipc::process_of(objs, p.handles, Handle(a[2]), Rights::NONE)
            .ok()
            .filter(|&(obj, pid, _, _)| {
                super::with_process(pid, |q| q.obj() == Some(obj)) == Some(true)
            })
            .map_or(u64::MAX, |(_, pid, _, _)| pid),
    )
}

/// `debug_stat` 247 to 249 (T305 B, the VMO families): 247 the times a hart found a family's lock taken since boot, over every family; 248 the
/// same for the family of the caller's VMO handle `a2` alone since it was made (all ones for a handle that is not a VMO's, or a family gone);
/// 249 the families alive. `None` for any other selector. A frame of its own (KT13). `VMOSTORE` after the objects' locks.
#[inline(never)]
fn family_stat(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Option<u64> {
    Some(match a[1] {
        247 => crate::vmofam::family_spins(),
        248 => ipc::vmo_of(objs, p.handles, Handle(a[2]), Rights::NONE)
            .ok()
            .and_then(crate::vmofam::spins_of)
            .unwrap_or(u64::MAX),
        249 => crate::vmofam::family_count() as u64,
        // (VID5) 396: the parent links above the VMO of the caller's handle `a2` (a File's too, STR23: the copy a fork's chain hangs from), at most `ksys::LINKS_STAT_MAX` (all ones for a
        // handle that is not a VMO's or a File's): how deep a forking parent's chain is. A section of the VMO's family, after the objects' locks
        396 => ipc::vmo_or_file_of(
            objs.registry_for_call(),
            p.handles,
            Handle(a[2]),
            Rights::NONE,
        )
        .map(|h| ksys::vmo_links(&mut crate::vmofam::Session::local(), h.vmo))
        .unwrap_or(u64::MAX),
        250 => crate::vmofam::cell_count(),
        // 478 to 481 (DL10): 478 watches the family of the caller's VMO handle `a2` (1: it does), 479 its takes on census path `a2`, 480 the takes of the
        // family of VMO handle `a2` since it was made, 481 the remote TLB fences the kernel has asked the firmware for since boot, 482 the flushes of a dying space made with a frozen image's family locked
        478 => ipc::vmo_of(objs, p.handles, Handle(a[2]), Rights::NONE)
            .ok()
            .map_or(0, |r| u64::from(crate::vmofam::watch_family(r))),
        479 => crate::vmofam::watched_takes(a[2]),
        480 => ipc::vmo_of(objs, p.handles, Handle(a[2]), Rights::NONE)
            .ok()
            .and_then(crate::vmofam::takes_of)
            .unwrap_or(u64::MAX),
        481 => crate::smp::remote_fences(),
        482 => crate::smp::frozen_flushes(),
        _ => return None,
    })
}

/// `debug_stat` 220, 221 and 244 to 246 (T160, T303; test kernels and the release-suite kernel; a release kernel answers 0): 220 and 221 as above;
/// 244 the frames the kernel-stack window holds (`kstack::frames_held`: the mapped slots' pages and the tables of every slot made); 245 the slots trimmed since boot; 246 the
/// stack window's walk oracle (T227's, with holes since T303: 0 when the frames the kernel's table holds under the window are what the formula says, else 1, with both
/// printed). `None` for any other selector. A frame of its own (KT13). The slot lock, `KPT` and the hart's frame guard (no lock) after the objects' locks, as the memory
/// locks are taken after it.
#[inline(never)]
fn kstack_stat(which: u64) -> Option<u64> {
    if !matches!(which, 220 | 221 | 244..=246) {
        return None;
    }
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        Some(match which {
            220 => crate::kstack::free_slots() as u64,
            221 => crate::kstack::slots_refused(),
            244 => crate::kstack::frames_held() as u64,
            245 => crate::kstack::slots_trimmed(),
            _ => {
                let (walked, formula) = crate::kstack::frames_walked();
                if walked == formula {
                    0
                } else {
                    use core::fmt::Write;
                    let _ = writeln!(
                        crate::console::Console,
                        "kstack: the stack window holds {walked} frames, the formula says {formula}"
                    );
                    1
                }
            }
        })
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    Some(0)
}

/// `debug_stat` 310 to 315 (KSC1, OD275): the lock-take counters of class number `class` (`klock::Class` as a number, `abi::lock_class`, 1 to 29; all ones
/// for any other number). 310, 311 and 312 are the takes, the contended takes and the time the contended ones waited (the `time` counter's units) on the
/// calling hart since boot, as `(hart << 48) | count`; 313, 314 and 315 are the same summed over every started hart. A frame of its own (KT13).
///
/// The counters `debug_stat` 310 to 318 and 349 to 353 read, all with no lock (351 to 353, LA1: one cell of the lock census: `a2` a path id, `a3` a class number
/// (351: the takes outside refills, 352: in refills, summed over the harts; 353: the entries of path `a2`); `u64::MAX` when the kernel line did not say `census=on`,
/// or for a path or class that is out of range).
#[inline(never)]
fn lock_stat_value(a: [u64; 6]) -> u64 {
    if matches!(a[1], 351..=353) {
        census_stat(a[1], a[2], a[3])
    } else if matches!(a[1], 349..=350) {
        crate::lockcheck::watched_takes(if a[1] == 349 {
            crate::lockcheck::Watched::Collector
        } else {
            crate::lockcheck::Watched::As
        })
    } else if a[1] == 318 {
        obj_hold_stat()
    } else if a[1] >= 316 {
        attention_stat(a[1], a[2])
    } else {
        lock_stat(a[1], a[2])
    }
}

/// `debug_stat(debug, which)` (HD4): a counter of the kernel, for a program that holds a debug resource with INSPECT. **No `OBJ0`** (ORG4, ODL1): the handle
/// found through the caller's table, then the selector, which reads atomics or takes the locks of what it looks at. A frame of its own (KT13).
///
/// 300 (AC6, KW1): the `irq::window()` passes of the calling thread's last system call before this one (the suite's check that a sliced call takes its
/// preemption points: one test per sliced work class). The quiet `futex_wait`, `futex_wake` and `thread_yield` leave it as it was (they make none).
#[inline(never)]
fn debug_stat_view(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    let handles = ksys::Handles::new(p.handles);
    ipc::debug_of(objs, &handles, Handle(a[0]), Rights::INSPECT).map_err(|e| (e, None, None))?;
    #[cfg(feature = "fault-alloc")]
    if let Some(v) = fault_alloc_stat(objs, a) {
        return Ok((Some(v), None));
    }
    let v = match a[1] {
        300 => crate::percpu::this()
            .last_call_windows
            .load(Ordering::Relaxed),
        // (347: `a[2]` 1 puts the calling thread in the set whose own takes of `COLLECTOR` and `AS` are counted (349, 350), 0 empties the set and
        // starts the counts from 0; 1 when done, 0 when the set (four threads) is full)
        347 => u64::from(crate::lockcheck::watch(a[2] == 1, thread::current() as u64)),
        332 => crate::ledger::PRESSURE.commit_available(),
        // (442, WN2: what the calling thread was made with)
        442 => thread::wait_state(),
        // (441, the suite: the threads asleep on the object the handle `a[2]` names, `u64::MAX` for a handle that names none; the proof that a thread is asleep on THIS object)
        441 => ipc::debug_waiters_on(objs, &handles, Handle(a[2])).unwrap_or(u64::MAX),
        // (the suite: the stall report now, as a hang would print it, so that a test can make one of a system with many threads)
        #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
        476 => {
            crate::stalldiag::report_now();
            0
        }
        // (OMM3, test kernels: the calling thread's next `vmo_commit` answers NO_MEMORY before it does anything, so its reclaim pass and retry run)
        #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
        375 => {
            COMMIT_NO_MEMORY.store(
                (thread::current() as u64).wrapping_add(1),
                Ordering::Relaxed,
            );
            0
        }
        // (the physical address of a mapped page: the caller's own space, under its own lock)
        164 => phys_in(p.aspace, a),
        // (the host-pause detector's readings and its heartbeat: atomics, no state)
        216..=218 => pause_stat(a),
        // (T294: audit the frame ledger: it stops the other harts and takes what it reads under its own locks)
        230 => crate::ledger::stat(),
        // (OLF4; test kernels: `a[2]` names a hart and `a[3]` is 1 to make a kernel thread pinned to it (1: made; 0: refused, the hart is offline or going) or 0
        // to end that thread. No lock held: the thread's end is waited for)
        380 => pin_probe(a),
        _ => view_counter(objs, a).unwrap_or_else(|| stat_value(objs, p, a)),
    };
    Ok((Some(v), None))
}

/// The lock counters and the registry's and collector's counters of `debug_stat_view`'s selectors (a frame of its own: KT13).
#[inline(never)]
fn view_counter(objs: &ipc::Kobjs, a: [u64; 6]) -> Option<u64> {
    match a[1] {
        310..=318 | 349..=353 => Some(lock_stat_value(a)),
        // (LOCKWAIT, B2) 385: the longest wait of any hart for a lock of class `a2`, in the `time` counter's units; 0 unless built with `latency-trace`
        385 => Some(klock::stats::class_of(a[2]).map_or(u64::MAX, crate::latency::lock_wait_max)),
        // (OMM4) 376: 1 while a drain of dying VMOs is pending (`DRAIN_PENDING`), 377 the units of the drain begun since boot (by the memory worker, a helper or an idle
        // hart's scrub), 378 the items the memory worker has run since boot
        376..=378 => Some(drain_stat(a[1])),
        // (VID4, OD418 (3)) 395: the walks up a chain that finished in one hold of the family's lock after two restarts (a run that leans on them shows up here)
        395 => Some(kcore::aspace::CHAIN_ONE_HOLDS.load(Ordering::Relaxed)),
        // (AVR1) 397: the reaps of dead pagers' waiters their closes' payers made since boot (a pager's death is the close's own act: no worker runs it)
        397 => Some(super::pagers::reaps()),
        // (AVR6) 398: the waiters registered on swap areas' pagers (a read for a page out on swap, a room wait): 0 when nothing waits for swap (test kernels and the release-suite kernel only, with 401 and 402)
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        398 => Some(super::pagers::swap_waiters()),
        // (AVR6) 401: the pages' waiters ended NO_MEMORY by the starved entry's S5 branch since boot; 402: the areas flushed by an answer on another area since boot
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        401 => Some(kcore::starved::S5_ENDS.load(Ordering::Relaxed)),
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        402 => Some(kcore::starved::OTHER_FLUSHES.load(Ordering::Relaxed)),
        // (AVR6) 403: the areas' starved marks as a bitmask of their table slots; 404 (`a2` nonzero sets, zero clears; answers the old setting): `in_begin` finds no frame for a
        // read; 405 (`a2`: the area's slot plus one, 0 clears): the entry/answer handshake of the swap tests, for the entries of that area (it also clears the handshake's flags); 406: 0 no entry has stopped, 1 an entry is (or was) stopped between its two accesses, 2 its stop ended by the bound and not by the answer. Test kernels only (the feature `test-knobs`)
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        403 => Some(kcore::swap::starved_mask()),
        // (AVR2) 410: the read requests' counters, by index in `kcore::aread::stats` (`a2`): steps run, requests registered with a pager, completed, freed, closes that found a request
        // complete, in a step and registered, requests freed by a stepper that found the close (test kernels and the release-suite kernel only)
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        410 => Some(kcore::aread::stats::read(a[2])),
        #[cfg(feature = "test-knobs")]
        404 | 405 => Some(kcore::swap::set_knob(a[1], a[2])),
        #[cfg(feature = "test-knobs")]
        406 => Some(kcore::swap::entry_state()),
        // (OLF3) the preemption points between two slices of the teardowns' handle drains since boot
        379 => Some(super::lifecycle::DRAIN_POINTS.load(Ordering::Relaxed)),
        // (HR2) 457: the most threads there have been at once with their charge given back and not ended (debug builds; else 0)
        457 => Some(crate::thread::uncharged_peak()),
        // (HR2) 461: `a2` = 1 has the calling thread's next `finish_full` find its hart's spare buffers gone once it has paid (1 if armed, 0 in a
        // build with no debug assertions), `a2` = 2 disarms; `a2` = 0: how many times that has happened
        461 => Some(super::hot::lose_hart_bufs(a[2])),
        460 => Some(super::lifecycle::LEFT_AT_END.load(Ordering::Relaxed)),
        // (STR14) 413: the hold nodes of the donation graph made and not retired (a file's append hold, a stream's seek hold: one each, made with the record and retired after it)
        413 => Some(crate::thread::hold_nodes_live() as u64),
        // (KLIM8, T278) 387: the processes on their way out that the leak report lists now (one line each)
        387 => Some(super::dying::listed() as u64),
        // (KLIM8) 388: the most processes on the dying record at once; 389: the processes recorded since boot
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        388 => Some(super::dying::peak()),
        #[cfg(any(not(feature = "release"), feature = "release-suite"))]
        389 => Some(super::dying::claims()),
        _ => collector_stat_of(objs, a),
    }
}

/// `debug_write(debug, ptr, len)` with no `OBJ0` (ORG4): the handle (a debug resource with WRITE), the length, the copy from the caller's memory, the console, and the
/// verdicts added to the tally (atomics).
#[inline(never)]
fn debug_write_view(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    let handles = ksys::Handles::new(p.handles);
    ipc::debug_of(objs, &handles, Handle(a[0]), Rights::WRITE).map_err(|e| (e, None, None))?;
    let len = a[2] as usize;
    if len > MAX_DEBUG_WRITE {
        return fail(Status::TooBig);
    }
    match copy_debug_bytes(p.aspace, a[1], len) {
        Ok(bytes) => {
            show_debug_write(&bytes);
            Ok((None, None))
        }
        Err((status, need)) => {
            if let Some(need) = need {
                crate::vmofam::put_need(*need); // (the call waits for the page: `need_restart` reads it)
            }
            fail(status)
        }
    }
}

#[inline(never)]
fn census_stat(which: u64, path: u64, class: u64) -> u64 {
    let (Ok(path), Ok(class)) = (usize::try_from(path), usize::try_from(class)) else {
        return u64::MAX;
    };
    if !crate::census::on() || path >= klock::census::PATHS {
        return u64::MAX;
    }
    if which == 353 {
        return crate::census::entries(path);
    }
    if klock::census::cell(path, class, false).is_none() {
        return u64::MAX;
    }
    crate::census::takes(path, class, which == 352)
}

#[inline(never)]
fn lock_stat(which: u64, class: u64) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    let Some(class) = klock::stats::class_of(class) else {
        return u64::MAX;
    };
    let field = |c: klock::stats::Counts| match which {
        310 | 313 => c.takes,
        311 | 314 => c.contended,
        _ => c.waited,
    };
    let low = (1u64 << 48) - 1;
    if which <= 312 {
        // (interrupts off, so the thread is not moved between the hart's index and its counters)
        let was = crate::irq::save_and_disable();
        let me = crate::percpu::this();
        let v = ((me.index.load(Relaxed) as u64) << 48) | (field(me.lock_stats.get(class)) & low);
        crate::irq::restore(was);
        v
    } else {
        (0..crate::smp::started())
            .map(|h| field(crate::percpu::hart(h).lock_stats.get(class)))
            .fold(0u64, u64::wrapping_add)
    }
}

/// `debug_stat` 318 (OSP4 part 3, in every build): the longest hold of an object lock (`OBJ`, the outermost of a nested pair) on the calling hart since the
/// last reading, in the `time` counter's units, as `(hart << 48) | ticks`; the reading starts the next stretch from 0. What the suite's
/// `a_big_message_is_copied_outside_the_lock` compares for a big and a small message. A frame of its own (KT13).
#[inline(never)]
fn obj_hold_stat() -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    // (interrupts off, so the thread is not moved between the hart's index and its record)
    let was = crate::irq::save_and_disable();
    let me = crate::percpu::this();
    let low = (1u64 << 48) - 1;
    let v = ((me.index.load(Relaxed) as u64) << 48) | (me.obj_hold_max.swap(0, Relaxed) & low);
    crate::irq::restore(was);
    v
}

/// `debug_stat` 316 and 317 (KSC2, K6): of the hart whose index is `a[2]` (`u64::MAX` for a hart that was not started), since boot, in every build: 316 the attention kicks
/// sent to it (a kill, stop or suspend of the process it was running), 317 the traps from user mode on it that found the running process's attention word moved since
/// its last return to user mode, so took the full path (a thread's first entry, which has seen nothing, is not one). The suite's
/// `killing_one_process_leaves_other_harts_quiet` reads both.
#[inline(never)]
fn attention_stat(which: u64, hart: u64) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    match usize::try_from(hart) {
        Ok(h) if h < crate::smp::started() => {
            let p = crate::percpu::hart(h);
            if which == 316 {
                p.attention_kicks.load(Relaxed)
            } else {
                p.attention_full.load(Relaxed)
            }
        }
        _ => u64::MAX,
    }
}

/// `debug_stat` 241 to 243 (T304; test kernels and the release-suite kernel, like 219; a release kernel answers 0): the takes of `VMO` (241),
/// the outermost entries of the job ledger's gate (242, `JOBS`'s takes until LGS3) and `FRAME` (243) on the calling hart since boot (`PerHart::mem_takes`), as (hart << 48) | takes, so a test can say how many
/// memory-lock takes a stretch of its calls cost on the hart it ran on, and see that it did not move. `None` for any other selector. A frame
/// of its own (KT13).
#[inline(never)]
fn mem_take_stat(which: u64) -> Option<u64> {
    let i = which.checked_sub(241).filter(|&i| i < 3)?;
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        let me = crate::percpu::this();
        let hart = me.index.load(core::sync::atomic::Ordering::Relaxed) as u64;
        let takes = me
            .mem_takes
            .get(i as usize)
            .map_or(0, |c| c.load(core::sync::atomic::Ordering::Relaxed));
        Some((hart << 48) | (takes & ((1 << 48) - 1)))
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = i;
        Some(0)
    }
}

/// `debug_stat` 216 to 218 (see `debug_stat_value`), a frame of its own (KT13).
#[inline(never)]
fn pause_stat(a: [u64; 6]) -> u64 {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        let now = crate::timer::now_ns();
        match a[1] {
            216 => match crate::pause::covering(a[2], now, a[3]) {
                kcore::pause::Cover::Pause { hart, late_us } => {
                    crate::pause::say(hart, late_us);
                    kcore::pause::encode(Some((hart, late_us)))
                }
                kcore::pause::Cover::OneHart { hart, late_us } => {
                    crate::pause::say(hart, late_us);
                    0
                }
                _ => 0,
            },
            217 => crate::pause::paused_in(a[2], now),
            // (the full way of 451, `stamp_call` refused: it stamps nothing, and no earlier stamp may span what it does)
            451 => {
                crate::pause::unstamp();
                0
            }
            452 => {
                let h = a[2] as usize;
                if !cfg!(feature = "test-knobs") || h >= crate::smp::started() {
                    return 0;
                }
                if a[3] == 0 {
                    crate::smp::LATE_PLANT_NS
                        .store(crate::smp::LATE_PLANT_DEFAULT_NS, Ordering::SeqCst);
                    return 1;
                }
                crate::smp::LATE_PLANT_NS.store(a[3].min(20_000_000), Ordering::SeqCst);
                crate::smp::send_ipi(h, crate::percpu::IPI_LATE_PLANT);
                1
            }
            454 => crate::smp::LATE_PLANT_ENDED_NS.load(Ordering::SeqCst),
            _ => {
                crate::pause::STAMPER.store(
                    crate::percpu::this().cur_pid.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
                crate::pause::watch(a[2].min(60_000).saturating_mul(1_000_000));
                0
            }
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = a;
        0
    }
}

/// `debug_stat`'s counters (the handle was checked).
#[inline(never)]
fn debug_stat_value(objs: &ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> u64 {
    // 145: where wired source `a2` is delivered, as (interrupt file << 16) | identity, or all ones without a Live route (IOMMU5: the
    // suite aims a device's message at an identity the kernel gave an object, to see that it is refused). The route table's own lock.
    if a[1] == 145 {
        let at = u32::try_from(a[2]).ok().and_then(crate::aia::route_of);
        return at.unwrap_or(u64::MAX);
    }
    // 148 (IOMMU7): where the vector of the caller's interrupt handle `a2` sends its notices (the fenced entry's target), as
    // (interrupt file << 16) | identity, or all ones for anything else
    if a[1] == 148 {
        let at = crate::iommu::vector_route(objs, p.handles, a[2]);
        return at.unwrap_or(u64::MAX);
    }
    // 455 (T284): a test's spinner says it has reached its spin; counts up and answers 0.
    if a[1] == 455 {
        crate::smp::SPINNERS_READY.fetch_add(1, Ordering::SeqCst);
        return 0;
    }
    // 216 to 218 (T284, test kernels and the release-suite kernel; a release kernel answers 0 and does nothing). 216: whether a pause of
    // the host covered the window from `a2` (nanoseconds on the clock `clock_ns` reads) to now for a test whose bound is `a3`
    // microseconds (two harts took a timer interrupt more than `a3` late inside it, `kcore::pause::covering`, or one hart was shown not to
    // have run that long, OD469), as (hart << 48) |
    // microseconds late of the worst, 0 for none. 217: how long the harts were not taking their timer interrupts inside that window,
    // summed over the harts, counting samples at least 2 ms late (microseconds). 218 (the one selector with an effect, bounded: the
    // debug resource is the trusted suite's, HD4): for the next `a2` milliseconds (at most 60 s, so a test that dies with it on does
    // not leave it on for long; 0 stops it) every hart keeps a timer deadline at most 1 ms ahead.
    // 451 and 452 (T284, the same kernels): 451 stamps the calling thread's hart for the witness (OD469), or with `a2` 1 takes the
    // hart's stamp back (a stamping thread that ends), and answers the hart plus one; 452 holds hart `a2` for `a3` nanoseconds (at most 20 ms) with interrupts off, the planted delay of the check's control;
    // 454 answers when (`clock_ns`) the last such hold was due to end.
    if matches!(a[1], 216 | 217 | 218 | 451 | 452 | 454) {
        return pause_stat(a);
    }
    // 219 (T226, OD160; test kernels and the release-suite kernel, like 216 to 218; a release kernel answers 0 and does nothing): the next
    // user thread the calling thread creates is placed only on the hart it is created on (a test-only pin: with a priority below
    // its creator's it cannot run before the creator blocks, which makes "killed before it ran" deterministic). Answers 1 when set.
    if a[1] == 219 {
        #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
        {
            thread::pin_next_spawn();
            return 1;
        }
        #[cfg(all(feature = "release", not(feature = "release-suite")))]
        return 0;
    }
    // 220 (T160; test kernels and the release-suite kernel, like 219; a release kernel answers 0): the kernel stack slots that are free (made, with their
    // frames, and not in use), so a test can use them all up and know the next thread needs a slot made from fresh frames
    // 221: how many times a kernel stack slot could not be made for want of memory (a test that drains the frames sees its refusal came from there)
    if let Some(v) = kstack_stat(a[1]) {
        return v;
    }
    // 231 (T297 fixer; test kernels and the release-suite kernel, like 219 to 221; a release kernel answers 0): the number of the last reachability sweep begun
    // (`ObjectTable::sweep_epoch`), so a test can say how many sweeps a stretch of teardowns ran
    if a[1] == 231 {
        #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
        return objs.sweep_epoch();
        #[cfg(all(feature = "release", not(feature = "release-suite")))]
        return 0;
    }
    if let Some(v) = mem_take_stat(a[1]) {
        return v;
    }
    // 232 (T254): the frames of kernel stacks and page tables the jobs pay for in kernel bytes (`Jobs::kernel_frames`, the ledger's L6), so a
    // test that weighs the kernel heap against what a job was charged in kernel bytes can take out what is frames, not heap.
    if a[1] == 232 {
        return kmem::jobs().jobs().kernel_frames();
    }
    if let Some(v) = commit_stat(a[1], a[2]) {
        return v;
    }
    // 373 and 374 (OMM2): the fence sleepers linked in every family now (0 at rest), and the joins of a walk's fence since boot
    match a[1] {
        373 => return super::fence::FENCE_LINKED.load(Ordering::Relaxed),
        374 => return super::fence::FENCE_JOINS.load(Ordering::Relaxed),
        // 420 and 421 (NR5): the sleepers linked on a call's list in every space now (0 at rest), and the joins of such a list since boot
        420..=422 | 429 | 430 => return super::spaceop::stat(a[1]),
        // 423 to 425 (NR3, test kernels): the suite's pause between two batches of a `pager_supply` (`calls::supply_hook_stat`)
        423..=428 => return super::calls::supply_hook_stat(a[1]),
        // 431 to 437 (NR5, NR6, NR3, test kernels): the suite's pauses in a range call and in a walk (`spaceop::pause_stat`)
        431..=437 => return super::spaceop::pause_stat(a[1]),
        _ => {}
    }
    // 132 (T243, debug builds): print every hart's scheduler state, the record of every thread that is not idle and the processes that are not
    // finished, for a test that failed
    if a[1] == 132 {
        #[cfg(debug_assertions)]
        {
            thread::dump_sched();
            super::dump_state();
        }
        return 0;
    }
    thread::wake_stat(a[1])
}

/// `debug_stat` 200 to 208 (KT9, the allocation-failure kernel): `None` for any other selector.
#[cfg(feature = "fault-alloc")]
#[inline(never)]
fn fault_alloc_stat(objs: &ipc::Kobjs, a: [u64; 6]) -> Option<u64> {
    match a[1] {
        // KT9 (guest half): 200 arms the calling thread (`a2` = N), 201 disarms and says whether the failure was injected, 202 counts
        200 => {
            crate::heap::faultalloc::arm(a[2]);
            return Some(0);
        }
        // 208: arm persistently: every class-R allocation from the Nth on fails
        208 => {
            crate::heap::faultalloc::arm_persist(a[2]);
            return Some(0);
        }
        // 207: suspend (`a2` = 1) or resume (0) counting and failing, so that a scenario arms only the call under test
        207 => {
            crate::heap::faultalloc::pause(a[2] != 0);
            return Some(0);
        }
        201 => return Some(u64::from(crate::heap::faultalloc::disarm())),
        202 => return Some(crate::heap::faultalloc::count()),
        // (WN3) 444: every hot call takes the full path (`a2` = 1) until 201 or 444 with 0; 445: the sections made since boot
        444 => {
            crate::heap::faultalloc::set_full_path(a[2] != 0);
            return Some(0);
        }
        // (WN3) 446: every class-R allocation is refused from the calling thread's next `channel_reply_wait` wait half on
        446 => {
            crate::heap::faultalloc::arm_at_wait_half();
            return Some(0);
        }
        // (WN5) 447: the calling thread's calls find no section for their context at entry (`a2` = 1), until 201 or 447 with 0 (`debug_stat` itself
        // excepted); 448: the removed-handle notes and references its own section found no room for, since the thread began
        447 => {
            crate::heap::faultalloc::set_no_section(a[2] != 0);
            return Some(0);
        }
        448 => {
            // (the call is on that section itself, a hart with none to spare: no count, and not a zero)
            let Some(own) = crate::thread::own_sec_take() else {
                return Some(u64::MAX);
            };
            let short = own.gone_short();
            crate::thread::own_sec_put(own);
            return Some(u64::from(short));
        }
        // 450: the calling thread's calls find no section (447) from the next wait a call gives its hart's section back for
        450 => {
            crate::heap::faultalloc::arm_at_parked_wait();
            return Some(0);
        }
        // (HR1) 453: `a2` is a handle for the calling thread's next spawn's stale round, or 0 (`faultalloc::test_knob`)
        453 => {
            crate::heap::faultalloc::test_knob(a[2]);
            return Some(0);
        }
        // (HR2) 456: `a2` = n leaves a pending reap to the calling thread's nth meeting of it with a section held; 0 disarms, 1 if it was made
        // (`faultalloc::set_reap`)
        456 => {
            return Some(u64::from(crate::heap::faultalloc::set_reap(a[2])));
        }
        // (WN6) 449: every class-R allocation is refused from the calling thread's next `channel_call` wake on
        449 => {
            crate::heap::faultalloc::arm_at_call_wake();
            return Some(0);
        }
        445 => {
            return Some(
                crate::heap::faultalloc::SECTIONS_MADE.load(core::sync::atomic::Ordering::Relaxed),
            )
        }
        // (WN2) 443: every class-R allocation is refused from the calling thread's next park of a call on
        443 => {
            crate::heap::faultalloc::arm_at_park();
            return Some(0);
        }
        // 205: run a whole reachability sweep now (a destruction that found no memory leaks its objects until one runs: KT9)
        205 => {
            // (a pass already running began before what the caller just dropped: it is finished first, then a whole-graph sweep runs from every root, T265;
            // OSP6: the in-flight collector does not reclaim a leaked reference, which only a sweep from the roots sees)
            super::collector::sweep_whole();
            return Some(0);
        }
        // 206: the registry's live objects
        206 => return Some(objs.live() as u64),
        // 204: the VMOs that exist, so a sweep can check a scenario leaves none behind
        204 => return Some(crate::vmofam::vmo_count()),
        _ => {}
    }
    None
}

/// `debug_stat` 164 (IOMMU12, test builds only): the physical address of the page the caller has mapped at user address `a[2]`, or all ones. The suite needs it
/// to aim a device or a pattern check at a frame now that no call tells a physical address (IOMMU-SPEC 4.8); it is behind the debug resource with INSPECT like
/// 100 and 104, which already say where RAM and the kernel are, and a release kernel answers all ones. No lock but the space's own, as the fault path (AS1;
/// ORG4). A frame of its own (KT13).
#[inline(never)]
fn phys_in(aspace: &alloc::sync::Arc<klock::aslock::AsCell>, a: [u64; 6]) -> u64 {
    // (a release kernel has no translate path here at all: the code below is not compiled into it, so the answer cannot depend on a
    // run-time flag)
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = (aspace, a);
        u64::MAX
    }
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        if a[2] >= abi::user::TOP {
            return u64::MAX;
        }
        let _as = klock::aslock::AsCell::hold(aspace);
        let mut k = kmem::frame_ops(); // (a walk of the table reads frames: the hart's frame guard, no lock, after `AS`)
        aspace
            .held_ref()
            .table()
            .translate(k.mm(), a[2])
            .map_or(u64::MAX, |t| (t.pfn << 12) | (a[2] & 0xfff))
    }
}

/// Calls the kernel refused as BAD_SYSCALL, a number it does not know (`debug_stat` 131): the system library answers `clock_get` in user mode, and
/// `port_wait` with `port_wait_many`, and the kernel has no number for either (OD158 (3), T313, AC1), so a library whose clock entered the kernel would
/// move it. Counted after the reply, so no call's own path pays for it.
static UNKNOWN_CALLS: AtomicU64 = AtomicU64::new(0);

/// The calls the full path made again after a hot call slept and fell back (`quiet_call_moved`), since boot: `debug_stat` 356, so a test can see that an
/// interrupted `object_wait`, which sleeps on the quiet path and ends on the full one, took that way.
pub static QUIET_FALLBACKS_AFTER_SLEEP: AtomicU64 = AtomicU64::new(0);

/// The calls refused as BAD_SYSCALL since boot (`debug_stat` 131).
pub fn unknown_calls() -> u64 {
    UNKNOWN_CALLS.load(Ordering::Relaxed)
}

/// A user page fault resolved with **no big kernel lock** (L17 part c, KERNEL-V1-SPEC 4.5): the faulting hart takes its process's `AS` lock,
/// then the memory locks (`VMO`, the ledger's gate) and a frame operation (no lock), maps the page, and lets go. True: the page is mapped and the thread retries the instruction.
/// False: nothing was changed that the full path would not do again (a bad address, a region that is not there, a page a pager has not
/// supplied, no memory), and the trap takes the full path, which finds the same answer and acts on it (a kill, a pager wait).
///
/// The process is the one `activate_current` (or the thread's first entry) recorded for this hart: the faulting thread belongs to it, and a
/// process is torn down only when its last thread has gone, so the cell outlives this call. The lock is what keeps the space from changing under
/// the fault: every other reach of the space (a map, an unmap, a protect, a copy) holds it too (AS1).
pub fn page_fault_quiet(frame: &mut crate::trap::TrapFrame) -> bool {
    use crate::arch::{FaultKind, UserTrap};
    let UserTrap::Fault(fault) = frame.decode_user() else {
        return false;
    };
    if fault.kind != FaultKind::PageFault || fault.address >= abi::user::TOP {
        return false;
    }
    let cell = crate::percpu::this().cur_as.load(Ordering::Acquire);
    if cell.is_null() {
        return false;
    }
    // SAFETY: see above: the hart runs a thread of the process the cell belongs to, so the cell's `Arc` is alive for the whole call.
    let cell = unsafe { &*cell };
    let access = fault.access.unwrap_or(Access::Read);
    let r = {
        let _as = cell.lock();
        let space = cell.held_mut();
        let r = {
            // (a local session: the pager-need slot is the kernel copies' of syscalls on other harts, and this fault leaves it as it found it; the
            // need it may meet is in its error, and the full path asks again)
            let mut mem = crate::vmofam::Session::fault();
            // (MM8) translations this fault took away from the space (a write that replaced a shared page): every hart drops its TLB **before** the
            // thread runs on, by this fault's own hart, and before the family's section ends (TLB2): the harts and ASIDs that ran this space, read
            // now that its entries are gone, and the page that was replaced (OD158 (1), T312)
            space.handle_fault_flushed_in(&mut mem, fault.address, access, &mut |batch| {
                crate::smp::flush_space(cell, batch, true);
            })
        };
        // (T317, OMM4: the notice a store to a clean page of a pager's VMO owes the pager is the memory worker's, queued by the section's end: nothing here)
        r
    };
    // (OMM4: the section's end queued the memory worker's item (a notice, a drain) with the `AS` lock held, so its wake is owed: made here, where no lock is held;
    // one load when nothing is owed. The quiet return makes no other point where it would be)
    crate::deferred::kick_owed();
    // (T335 slice E, OD285) what this thread owes before it runs on is its own, read after `AS` is let go: its space's flush is done just above, and a
    // copy this fault logged is synced by this thread alone, on the full return (the walk takes locks and can switch threads). No global flag,
    // and nothing another hart does can add to it.
    let log_pending = crate::percpu::owed(|_, o| {
        o.take_own();
        o.is_pending()
    });
    let Ok(m) = r else {
        return false;
    };
    if m.exec > 0 {
        // (PL7) code made visible: every hart's instruction fetches must agree with memory before it runs
        crate::smp::icache_sync(m.exec);
    }
    kmem::flush_pages(m.first, m.last, crate::arch::aspace_current_asid());
    // The log's sync can switch threads, so it is the full return to user mode (`activate_current` after a switch).
    if log_pending {
        // (M31, OMM3: the sync with no lock, as the full fault path runs it: X7 keeps `irq::window` off a page fault's path, so the sync's points are switch
        // points, `copy_sync_point`; the return after it takes no lock, OSP7)
        super::calls::cow_sync_fault();
        return_tail(frame);
    }
    true
}

/// What the first half of the quiet `futex_wait` found.
enum QuietEnter {
    /// Nothing was changed that the full path would not do again.
    Fallback,
    /// The call is complete (a poll, or the word differs): the status to report.
    Done(abi::status::Status),
    /// The thread is queued: sleep (the futex it queued on and the deadline).
    Sleep(Key, u64),
}

/// The first half of `futex_wait_quiet`, in a frame of its own (the memory-lock guards would push the caller over the stack budget): translate, compare
/// and queue under the process's `AS` lock.
#[inline(never)]
fn futex_wait_enter(
    cell: &klock::aslock::AsCell,
    a: [u64; 6],
    pid: u64,
    node: &kcore::futex::FutexNode,
) -> QuietEnter {
    let _as = cell.lock();
    let space = cell.held_mut();
    let r = {
        // (a local session, as the quiet fault's: the slot is the kernel copies' on other harts)
        let mut mem = crate::vmofam::Session::local();
        ksys::futex_wait_resolve_in(space, &mut mem, pid, a)
    };
    let Ok(w) = r else {
        return QuietEnter::Fallback; // (the full path finds the same error, or the pager need, and acts on it)
    };
    if space.take_replaced() > 0 {
        // (the harts and ASIDs that ran this space, read now that its entries are gone, and the page that was replaced: OD158 (1), T312)
        crate::smp::flush_space(cell, &space.take_batch(), true);
    }
    // (MM8, COW1, T335 slice E) a first touch of a page of a VMO that has children logs a copy, under this thread's id, that it must sync before it
    // sleeps or returns: the full path syncs it (`cow_sync`), and nothing is queued yet, so it does the call again. Its own record, no global flag.
    if crate::percpu::owed(|_, o| {
        o.take_own();
        o.is_pending()
    }) {
        return QuietEnter::Fallback;
    }
    // (the enqueue under the held `AS`, the memory locks let go: `FUTEX` is before them)
    match ksys::futex_wait_enqueue(&futex_table(), &kmem::DirectMap, node, &w) {
        ksys::FutexCheck::Done(status) => QuietEnter::Done(status),
        ksys::FutexCheck::Sleep { key } => QuietEnter::Sleep(key, w.deadline),
    }
}

/// The sleep of `futex_wait_quiet` and the leave that ends it: `None` when the thread is still on the futex it queued on (the deadline or an event ended
/// the wait and nothing was reported: the full path does the call again, unless the process was killed, when there is nothing to report to: T344); otherwise the call's status. A wake took it out: OK. A requeue had moved it to
/// another futex and an event or the deadline ended the sleep: the call is not started again (that would put it back on the word it was moved from), it
/// reports as the full path's sleep does (INTERRUPTED if an interrupt is pending for the thread, TIMED_OUT if the deadline has passed) and otherwise ends as a
/// spurious wake, OK, which the contract allows (the caller checks its word and asks again with the same deadline; the return sees any kill or stop).
#[inline(never)]
fn quiet_sleep(
    (key, deadline): (Key, u64),
    word: &kcore::attention::Word,
    seen: u64,
    node: &kcore::futex::FutexNode,
) -> Option<Status> {
    thread::wait_deadline_futex_quiet(
        || {
            word.load() != seen
                || thread::interrupt_pending_own()
                // (OLF4: a suspended thread stops at its full path's wait, `suspend_blocks`)
                || thread::stop_owed_own()
                || !node.is_queued()
        },
        deadline,
    );
    match futex_table().leave_at(key, node) {
        // (T344: a killed thread's call is not made again: the full path would queue it once more, a walk of the bucket's keys that grows with the other
        // processes' sleepers, only for it to leave; the return to user mode sees the kill)
        kcore::futex::Left::Home => super::lifecycle::killed_now().map(|_| Status::Ok),
        kcore::futex::Left::Gone => Some(Status::Ok),
        kcore::futex::Left::Moved => {
            // (rare: the thread's own interrupt flag, no lock, TTB3)
            let interrupted = thread::take_interrupt_own();
            Some(if interrupted {
                Status::Interrupted
            } else if thread::now_ns() >= deadline {
                Status::TimedOut
            } else {
                Status::Ok
            })
        }
    }
}

/// `futex_wait` from user mode with **no big kernel lock** (L19, T213): the quiet path of the trap handler calls this with the frame past the call
/// instruction, `light_save` done and the return quiet. True: the call is complete (its result is in the frame, and the thread may have slept and
/// switched harts meanwhile). False: nothing was changed, and the trap takes the full path, which does the call from the beginning
/// (the caller puts `sepc` back before the call instruction).
///
/// The space is the one the hart recorded for its running process, held under its `AS` lock while the word is translated and compared and the
/// thread queued (the frame cannot go: every unmap and decommit takes `AS`); the memory locks are let go before the bucket lock is taken (`FUTEX`
/// comes before them). The sleep holds nothing. It ends in the table (a wake took the thread out: the call succeeded) or with the thread still in
/// it: the deadline, or the process's attention word moved (a kill, a stop, a suspend, an interrupt): the thread leaves the table (a leave that finds it
/// gone was a wake after all; one that finds it on another futex, where a requeue sent it, reports as the full path does, or ends as a spurious wake: `quiet_sleep`) and
/// otherwise **the call starts again on the full path**, which reports TIMED_OUT or INTERRUPTED as it always has. A thread whose process was killed does
/// not start it again: it ends at the return.
pub fn futex_wait_quiet(frame: &mut crate::trap::TrapFrame) -> bool {
    let a = [
        frame.arg(10),
        frame.arg(11),
        frame.arg(12),
        frame.arg(13),
        frame.arg(14),
        frame.arg(15),
    ];
    let me = crate::percpu::this();
    let (pid, cell) = (
        me.cur_pid.load(Ordering::Relaxed),
        me.cur_as.load(Ordering::Acquire),
    );
    // (the word this hart last saw, **before** the flags: a kill, stop or suspend marks its state and then moves the process's word, so one that lands after this
    // load makes the word differ from `seen` (the sleep's `ready` and the return both look), and one that landed before it is a difference here)
    let Some((word, seen)) = running_word() else {
        return false;
    };
    if word.load() != seen {
        return false;
    }
    if cell.is_null()
        || thread::stop_owed_own()
        || thread::interrupt_pending_own()
        || crate::percpu::owed(|_, o| o.is_pending())
    {
        return false;
    }
    // SAFETY: the hart runs a thread of the process the cell belongs to (`activate_current` recorded it), so its `Arc` is alive for the whole call; the
    // thread keeps running on whichever hart after a sleep, but the reference is also read after a sleep, on whichever hart (the word, in `quiet_sleep`'s `ready` and `cell.attention()`): the cell lives while this thread does.
    let cell = unsafe { &*cell };
    let who = thread::current() as u64;
    let Some(node) = super::waits::own_futex_node(who) else {
        return false;
    };
    let entered = futex_wait_enter(cell, a, pid, node);
    // (OMM4: a memory section of the key's resolution ended under the `AS` lock may have queued the memory worker's item with its wake owed: made here, no lock held)
    crate::deferred::kick_owed();
    let w = match entered {
        QuietEnter::Fallback => return false,
        QuietEnter::Done(status) => {
            reply(frame, fail(status));
            return true;
        }
        QuietEnter::Sleep(key, deadline) => (key, deadline),
    };
    QUIET_FUTEX_SLEEPS.fetch_add(1, Ordering::Relaxed);
    if a[3] & abi::futex_flags::SHARED != 0 {
        me.quiet_shared_sleeps.fetch_add(1, Ordering::Relaxed);
    }
    let Some(status) = quiet_sleep(w, cell.attention(), seen, node) else {
        return false;
    };
    reply(
        frame,
        if status == Status::Ok {
            Ok((None, None))
        } else {
            fail(status)
        },
    );
    if !activate_current_quiet(seen)
        || crate::percpu::owed(|_, o| o.is_pending())
        || thread::need_resched_pending()
    {
        // (a system call's tail: the owed syncs take their own locks and may take windows, then the return with no object lock, OSP7)
        super::calls::cow_sync();
        return_tail(frame);
    }
    true
}

/// AB8: is `pc`, the address of a system call instruction from user mode, inside the text of the running process's system library? A process with no library
/// (its range is zero) is not held to it. The `fault-skip-entry-check` build lets every call through (the negative control of the test).
pub fn call_from_library(pc: u64) -> bool {
    let me = crate::percpu::this();
    let (s, e) = (
        me.cur_lib_start.load(Ordering::Relaxed),
        me.cur_lib_end.load(Ordering::Relaxed),
    );
    cfg!(feature = "fault-skip-entry-check") || e == 0 || (s <= pc && pc < e)
}

/// `call_from_library` for the full path, which runs after the thread may have slept in a quiet call and woken on another hart: the range is the thread's own
/// (its binding), not the hart's.
pub fn call_from_library_of_thread(pc: u64) -> bool {
    if cfg!(feature = "fault-skip-entry-check") {
        return true;
    }
    match thread::user_binding() {
        Some(b) => b.lib.1 == 0 || (b.lib.0 <= pc && pc < b.lib.1),
        None => true,
    }
}

/// `futex_wake` from user mode with **no big kernel lock** (L14): the trap handler's quiet path calls this with the frame past the call
/// instruction. The process is the one `activate_current` recorded for this hart's running thread; the rest takes only the key's bucket lock
/// and the scheduler's own locks (a `SHARED` wake: that process's `AS` lock first, to read the word's mapping; false: nothing was done, the full path does the call). A wake that outranks this thread leaves `need_resched` set: the caller takes the lock for the switch.
pub fn futex_wake_quiet(frame: &mut crate::trap::TrapFrame) -> bool {
    let a = [
        frame.arg(10),
        frame.arg(11),
        frame.arg(12),
        frame.arg(13),
        frame.arg(14),
        frame.arg(15),
    ];
    let me = crate::percpu::this();
    let pid = me.cur_pid.load(Ordering::Relaxed);
    if a[2] & abi::futex_flags::SHARED == 0 {
        reply(frame, futex_wake(pid, a));
        return true;
    }
    // (IPF3: a `SHARED` wake reads the word's mapping under the running process's `AS` lock, as `futex_wait_quiet` does)
    let cell = me.cur_as.load(Ordering::Acquire);
    if pid == 0 || cell.is_null() {
        return false;
    }
    // SAFETY: the hart runs a thread of the process the cell belongs to (`activate_current` recorded it), so its `Arc` is alive for the whole call.
    let cell = unsafe { &*cell };
    let r = super::waits::futex_wake_in_cell(cell, pid, a);
    if matches!(r, Ok((Some(n), _)) if n > 0) {
        me.quiet_shared_wakes.fetch_add(1, Ordering::Relaxed);
    }
    reply(frame, r);
    true
}

/// Has nothing happened since this hart last returned to user mode that could end or stop the thread it is about to resume? (No lock needed: the
/// hart's `seen` and the running process's word are atomics, and the marks are set before the word moves. KSC2: the word is the running process's own,
/// so a kill or stop of another process does not make this return take the full path.)
pub fn user_return_is_quiet() -> bool {
    entry_epoch(true).is_some()
}

/// `user_return_is_quiet` for a check that the same trap makes again if it fails (`lock_free_syscall`'s, then the full syscall path's): not counted in `debug_stat` 317.
pub fn user_return_is_quiet_uncounted() -> bool {
    entry_epoch(false).is_some()
}

/// The return to user mode of a thread that made a syscall, with **no big lock** (L20): true when the process's attention word has not moved since the call began
/// (`entry`, from `syscall_entry_epoch`: `Some` only if the thread's return to user mode just before the call was quiet, so nothing was outstanding for it
/// then) and the thread's own record lets it install its address space on this hart without the allocator (`activate_current_quiet`: the process, the tag
/// of the current generation, the token, and the comparison of the word with `entry`). It must not be the hart's `attention_seen` that is compared at the end:
/// a thread that blocked in the call and was woken by a kill, a stop or a suspend returns on a hart whose last return was somebody else's, which has seen the
/// new word. False: the full path.
pub fn return_to_user_is_quiet(entry: Option<u64>) -> bool {
    let Some(seen) = entry else {
        return false;
    };
    activate_current_quiet(seen)
}

/// The value of the running process's attention word a syscall begins under, if the thread's return to user mode just before it was quiet (see
/// `return_to_user_is_quiet`).
pub fn syscall_entry_epoch() -> Option<u64> {
    entry_epoch(true)
}

/// Did a hot call begin on this hart's quiet path, sleep, and fall back to the full path that is about to make it again? The hart's `cur_as`, `cur_ht`
/// and `attention_seen` are then whatever the last thread to return to user mode here published, a process that may be gone (smoke run 48292281023: a
/// killed process's freed cell read for its handle table's growth record), so the full call reads none of them: no entry epoch (its tail takes the full
/// way) and no growth record (its settle looks under the lock). Read by the trap handler before the call and taken by [`user_syscall`] as the call begins.
pub fn quiet_call_moved() -> bool {
    crate::percpu::this().quiet_moved.load(Ordering::Relaxed)
}

fn entry_epoch(count: bool) -> Option<u64> {
    let (word, seen) = running_word()?;
    if word.load() == seen {
        Some(seen)
    } else {
        // (not the first entry of a thread, which has seen 0 and has not been told of anything: a word moved since the last return)
        if count && seen != 0 {
            crate::percpu::this()
                .attention_full
                .fetch_add(1, Ordering::Relaxed);
        }
        None
    }
}

/// A trap from user mode (called from the trap handler with interrupts off).
pub fn user_trap(frame: &mut crate::trap::TrapFrame) {
    user_trap_inner(frame);
    crate::chaos::point(crate::chaos::Point::ReturnToUser);
}

/// A trap from user mode, by kind (each a frame of its own: KT13).
pub(super) fn user_trap_inner(frame: &mut crate::trap::TrapFrame) {
    use crate::arch::{FaultKind, UserTrap};
    if frame.is_syscall() {
        user_syscall(frame);
        return;
    }
    match frame.decode_user() {
        UserTrap::Syscall => unreachable_syscall(),
        UserTrap::Fault(fault) if fault.kind == FaultKind::PageFault => {
            user_page_fault(frame, &fault)
        }
        UserTrap::Fault(fault)
            if fault.kind == FaultKind::Illegal && crate::fp::first_use(frame) =>
        {
            // The first floating-point instruction of this thread (slice A): the unit is now enabled
            // for it, from zeros; the instruction is retried. (A real illegal instruction traps again
            // with the unit on and ends the process below.)
        }
        UserTrap::Fault(fault) => fault_or_exit(&fault),
    }
}

/// A system call instruction from user mode.
#[inline(never)]
fn user_syscall(frame: &mut crate::trap::TrapFrame) {
    // (taken first, on the hart the trap is on, before anything of the call can switch and whatever the checks below say: a hot call that slept and fell back
    // says so, `quiet_call_moved`)
    let moved = crate::percpu::this()
        .quiet_moved
        .swap(false, Ordering::Relaxed);
    if moved {
        QUIET_FALLBACKS_AFTER_SLEEP.fetch_add(1, Ordering::Relaxed);
    }
    // AB8: the system call instruction is allowed only inside the system library; anywhere else it is an illegal instruction, and the
    // process ends (or its exception port hears of it)
    if !call_from_library_of_thread(frame.pc()) {
        raise_fault(ksys::exception::Fault {
            kind: abi::arch::fault::ILLEGAL,
            pc: frame.pc(),
            address: frame.pc(),
            cause: 8,
        });
        return;
    }
    frame.skip_trap_instruction(); // past the call instruction
                                   // (AC6, KW1: the preemption points of this call are counted from here; `debug_stat` 300 reads the count of the call before)
    crate::percpu::this()
        .call_windows
        .store(0, Ordering::Relaxed);
    syscall(frame, moved);
    // (MM8) a copy-on-write fault inside a kernel copy to or from user memory replaced translations this and other harts may cache
    super::calls::cow_sync();
    // (AC6: the windows of the call that ends here, for `debug_stat` 300; the hart is the one the thread is on now, which carries its count)
    let me = crate::percpu::this();
    me.last_call_windows
        .store(me.call_windows.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// A page fault from user mode: resolved in the process's address space, or waited for from its pager, or raised as an exception.
#[inline(never)]
fn user_page_fault(frame: &crate::trap::TrapFrame, fault: &crate::arch::Fault) {
    let va = fault.address;
    let (mut resolved, pager_need, miss) =
        resolve_user_fault(va, fault.access.unwrap_or(Access::Read));
    if miss == Miss::Fenced {
        // (T335 C: a walk over the page's VMO's mappings holds the access off (a write during a SNAPSHOT, any access to a supply's source), or a REPLACE holds the range (NR6): nothing
        // was mapped; the thread sleeps until the walk ends, lending the walker its priority, and the instruction is tried again)
        super::calls::cow_sync_fault();
        if let Some(need) = pager_need {
            if !fenced_wait(need) {
                // (a REPLACE held by this very thread: never reached, and no sleep could end; the access fails as one on no mapping does)
                fault_or_exit(fault);
            }
        }
        return;
    }
    // (MM9) the page is a pager's and was not supplied: wait for it with no lock held (PG1); on a supply the access is tried again, and
    // a pager that failed or died raises a PAGER exception
    let mut pager_status = None;
    if let Some(need) = pager_need {
        match pager_wait(need, false) {
            Ok(()) => resolved = true,
            Err(status) => pager_status = Some(status),
        }
    }
    // (MM8) a copy or a first touch of a page other mappings may show an older version of: drop those, on every hart (no lock held: OMM3)
    super::calls::cow_sync_fault();
    if resolved {
        return; // (the pages the fault mapped were flushed one by one above)
    }
    // a diagnostic for headless debugging (off by default: the tests crash programs
    // on purpose and the shell tests read the console line by line)
    if cfg!(feature = "fault-log") {
        fault_log_unresolved(frame, fault);
    }
    if miss == Miss::PastEnd {
        // (STR3: the page is at or past the end of a file its pager serves: the pager is not asked, and the access is the pager's failure, as a page a shrink took is)
        raise_fault(ksys::exception::Fault {
            kind: abi::arch::fault::PAGER,
            pc: fault.pc,
            address: fault.address,
            cause: i64::from(Status::InvalidArgs.code()) as u64,
        });
        return;
    }
    if miss == Miss::Stack {
        // (KLIM4, OD407 (4): the grow-down main stack could not commit its batch, a refusal that was final at once: the process ends as Linux's does when
        // stack growth fails, with its own kind, which its parent reads from the exit code; a handler may still take it, as any exception)
        raise_fault(ksys::exception::Fault {
            kind: abi::arch::fault::STACK_OVERFLOW,
            pc: fault.pc,
            address: fault.address,
            cause: fault.code,
        });
        return;
    }
    match pager_status {
        Some(status) => raise_fault(ksys::exception::Fault {
            kind: abi::arch::fault::PAGER,
            pc: fault.pc,
            address: fault.address,
            cause: i64::from(status.code()) as u64,
        }),
        None => fault_or_exit(fault),
    }
}

/// The wait of a fault that was held off (`FaultError::Fenced`): for a walk's hold on the page's VMO (the fence), or for the REPLACE that holds the range the page is
/// in (NR6: `SpaceOp`). Either way the thread sleeps until the hold ends, lending it its priority, and the instruction is tried again. A kill ends the wait (the
/// thread is on its way out); an interrupt does not stop a fault. `false`: the hold is this thread's own (never reached), and the access cannot be tried again. A
/// frame of its own (KT13).
#[inline(never)]
fn fenced_wait(need: kcore::aspace::PagerNeed) -> bool {
    match need.kind() {
        kcore::aspace::NeedKind::SpaceOp { pid, token } => {
            super::spaceop::wait(pid, token, false) != super::spaceop::Waited::Own
        }
        _ => {
            super::fence::wait(need);
            true
        }
    }
}

/// `fault-log`: a user fault that ends in an exception (a diagnostic for headless debugging).
#[cold]
#[inline(never)]
fn fault_log_unresolved(frame: &crate::trap::TrapFrame, fault: &crate::arch::Fault) {
    let _ = core::fmt::Write::write_fmt(
        &mut crate::console::Console,
        format_args!(
            "kernel: user fault, cause {}, pc {:#x}, address {:#x}, ra {:#x}, sp {:#x}\n",
            fault.code,
            fault.pc,
            fault.address,
            frame.arg(1),
            frame.arg(2)
        ),
    );
}

/// The fault at `va` in the calling thread's address space, under its lock and the memory locks: whether it was resolved, and the pager need it
/// met (the slot a kernel copy reads is emptied: the fault carries the need itself). With no lock held between the tries (OMM3, P10: nothing in a try reads
/// `UserState`).
#[allow(clippy::expect_used)] // INVARIANT: the process of a trapping thread exists
#[inline(never)]
fn resolve_user_fault(va: u64, access: Access) -> (bool, Option<kcore::aspace::PagerNeed>, Miss) {
    let (mut ok, mut need, mut miss) = resolve_user_fault_once(va, access);
    // (a walk holds the page off: not a refusal; KLIM4: a grow-down stack's refused commit is final at once, CONCURRENCY rule 4: no drain helped, no reclaim pass, no swap, no second
    // try; STR3: a page past the end of a file is final at once too)
    if matches!(miss, Miss::Fenced | Miss::Stack | Miss::PastEnd) {
        return (false, need, miss);
    }
    // (OMM4, owner answer 1: a page refused for want of room while a drain of dying VMOs is pending (a VMO this thread closed holds its pages and their charge
    // until the memory worker gives them back) helps the drain, with switch points between its units (X7), and is tried once more)
    if matches!(miss, Miss::NoMemory | Miss::Quota) && crate::vmofam::help_drain(help_stop) {
        (ok, need, miss) = resolve_user_fault_once(va, access);
        if let Miss::Fenced = miss {
            return (false, need, Miss::Fenced);
        }
    }
    let mut no_memory = miss == Miss::NoMemory;
    // (T321, OD153: a page the machine had no frame for, or no table frame, is tried once more after one reclaim pass, with nothing held: the fault's path holds
    // no lock, OMM3)
    if no_memory
        && super::calls::reclaim_pass(
            kcore::reclaim::IDLE_BATCH,
            kcore::reclaim::PASS_MAX_STEPS,
            super::calls::Between::Switch,
        ) > 0
    {
        let miss;
        (ok, need, miss) = resolve_user_fault_once(va, access);
        if let Miss::Fenced = miss {
            // (a walk began during the reclaim pass: held off, not refused)
            return (false, need, Miss::Fenced);
        }
        no_memory = miss == Miss::NoMemory;
    }
    // (T324, OD254: committed memory is always there to be had. With swap attached, a thread that finds no frame has pages written out and waits for one to
    // be freed; the page it needs is the next to be found, or the area died and the access fails as it did)
    let mut tries = 0u32;
    while no_memory && tries < super::calls::SWAP_RETRIES && super::calls::swap_make_room(1, false)
    {
        tries = tries.saturating_add(1);
        let miss;
        (ok, need, miss) = resolve_user_fault_once(va, access);
        if let Miss::Fenced = miss {
            return (false, need, Miss::Fenced);
        }
        no_memory = miss == Miss::NoMemory;
    }
    (ok, need, Miss::Other)
}

/// A help to the drain (a refused call's or a fault's) stops for a thread that was killed (its process's end is published with no lock, ORG4).
fn help_stop() -> bool {
    super::lifecycle::killed_now().is_some()
}

/// Why `resolve_user_fault_once` did not resolve a fault, where the caller acts on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Miss {
    /// Resolved, or a refusal the caller does not act on here.
    Other,
    /// No memory: a reclaim pass, or swap, and the fault is tried again.
    NoMemory,
    /// The VMO's job is at a limit (QUOTA, OD188): with a drain pending, the fault helps it and is tried again once (OMM4).
    Quota,
    /// A walk over the page's VMO's mappings holds it off (`FaultError::Fenced`, T335 C): the thread sleeps until a walk has ended since the value of
    /// the VMO's end counter here (read under the family's lock when the fault was refused), then the instruction is tried again. Or a REPLACE holds the
    /// range of the page (NR6): the thread sleeps until that REPLACE ends. (The need, a fence's or a space operation's, is the try's need.)
    Fenced,
    /// A fault on a page at or past the end of a file a pager serves (`FaultError::PastEnd`, STR3): final at once, nothing is asked and nothing waited for; the thread takes an
    /// exception of kind PAGER with the cause INVALID_ARGS, as it does for a page a shrink took.
    PastEnd,
    /// A fault on a page of the grow-down main stack whose commit was refused (`FaultError::StackQuota`, `StackNoMemory`; KLIM4): final, the process ends
    /// with `arch::fault::STACK_OVERFLOW`, and nothing is retried.
    Stack,
}

/// The fault at `va` in `aspace` (its lock held by the caller), under a local memory session: the answer, and the fence's need when a walk held it off
/// (the value of the VMO's end counter it saw). A frame of its own (KT13: the session's).
#[inline(never)]
fn fault_in_space(
    aspace: &klock::aslock::AsCell,
    va: u64,
    access: Access,
) -> (
    Result<kcore::aspace::MappedPages, kcore::aspace::FaultError>,
    Option<kcore::aspace::PagerNeed>,
) {
    // (a local session: the fault has the need in its error, and the slot a kernel copy reads is not touched)
    let mut mem = crate::vmofam::Session::fault();
    let r = aspace
        .held_mut()
        .handle_fault_flushed_in(&mut mem, va, access, &mut |batch| {
            // (MM8, TLB2: the replaced translations, before the family's section ends)
            crate::smp::flush_space(aspace, batch, true);
        });
    // (a fault a walk held off left its need, the fence's, in the session)
    let fence = mem.take_need().filter(|n| {
        n.pager == kcore::aspace::FENCE_PAGER || n.pager == kcore::aspace::SPACE_OP_PAGER
    });
    (r, fence)
}

/// `resolve_user_fault`'s one try: whether it was resolved, the pager need it met, and why it missed where the caller acts on it (`Miss`).
#[inline(never)]
fn resolve_user_fault_once(
    va: u64,
    access: Access,
) -> (bool, Option<kcore::aspace::PagerNeed>, Miss) {
    // (OSP5 item 3: the faulting thread's process and its space with no lock: the hart's publication, or the thread's own record when it slept since its
    // last return to user mode)
    let pid = super::own_pid();
    match pid {
        Some(pid) if va < abi::user::TOP => {
            // (the address space is a share of the process's cell: a reference count, no allocation)
            let Some(aspace) = own_space(pid) else {
                // (no such process in the table: the thread is its last, past the teardown that took it out; a thread with no process)
                if cfg!(feature = "fault-log") {
                    fault_log_no_process();
                }
                return (false, None, Miss::Other);
            };
            let _as = klock::aslock::AsCell::hold(&aspace);
            let (r, fence) = fault_in_space(&aspace, va, access);
            let mut pager_need = None;
            if let Ok(m) = &r {
                if m.exec > 0 {
                    // (PL7) code made visible: every hart's instruction fetches must agree with memory before it runs
                    crate::smp::icache_sync(m.exec);
                }
                // (the ASID this hart is running under, not the process's current tag: a refresh by another hart can have moved the tag while this
                // thread still runs under the old one)
                kmem::flush_pages(m.first, m.last, crate::arch::aspace_current_asid());
            }
            if let Err(kcore::aspace::FaultError::NeedPager(n)) = &r {
                pager_need = Some(*n);
            }
            if let Err(kcore::aspace::FaultError::Fenced) = &r {
                // (the fence's need: the held VMO and the value of its end counter it saw, OD284, NR2)
                pager_need = fence;
            }
            if cfg!(feature = "fault-log") {
                if let Err(e) = &r {
                    fault_log_failed(e, pid, va);
                }
            }
            let miss = match &r {
                Err(kcore::aspace::FaultError::NoMemory) => Miss::NoMemory,
                Err(kcore::aspace::FaultError::Quota) => Miss::Quota,
                Err(kcore::aspace::FaultError::Fenced) => Miss::Fenced,
                Err(kcore::aspace::FaultError::PastEnd) => Miss::PastEnd,
                Err(
                    kcore::aspace::FaultError::StackQuota
                    | kcore::aspace::FaultError::StackNoMemory,
                ) => Miss::Stack,
                _ => Miss::Other,
            };
            (r.is_ok(), pager_need, miss)
        }
        Some(pid) => {
            if cfg!(feature = "fault-log") {
                fault_log_above_top(pid, va);
            }
            (false, None, Miss::Other)
        }
        None => {
            if cfg!(feature = "fault-log") {
                fault_log_no_process();
            }
            (false, None, Miss::Other)
        }
    }
}

/// A share of the address-space cell of `pid`, the calling thread's own process, found with **no lock** in the process table's index (OSP5 item 3):
/// the header read in an epoch read section, with interrupts off for its length (a pin needs them off).
/// The share is a walker's (`super::proc_space`, PT2): the teardown waits for it before it vacates the cell, and the process is alive anyway while this
/// thread runs (a process is torn down only after its last thread ends); it is dropped when the fault is resolved.
fn own_space(pid: u64) -> Option<alloc::sync::Arc<klock::aslock::AsCell>> {
    super::proc_space(pid)
}

/// `fault-log`: a fault the address space did not resolve (the formatting in a frame of its own: KT13).
#[cold]
#[inline(never)]
fn fault_log_failed(e: &kcore::aspace::FaultError, pid: u64, va: u64) {
    let _ = core::fmt::Write::write_fmt(
        &mut crate::console::Console,
        format_args!("kernel: handle_fault failed: {e:?} (pid {pid}, va {va:#x})\n"),
    );
}

/// `fault-log`: a fault above the user half.
#[cold]
#[inline(never)]
fn fault_log_above_top(pid: u64, va: u64) {
    let _ = core::fmt::Write::write_fmt(
        &mut crate::console::Console,
        format_args!("kernel: fault above TOP (pid {pid}, va {va:#x})\n"),
    );
}

/// `fault-log`: a fault in a thread with no process.
#[cold]
#[inline(never)]
fn fault_log_no_process() {
    let _ = core::fmt::Write::write_fmt(
        &mut crate::console::Console,
        format_args!(
            "kernel: fault in thread {} with no process\n",
            thread::current()
        ),
    );
}

/// A fault the kernel cannot resolve (EX2): offered to the process's exception channel, then its job's and each ancestor's; the thread stops until a
/// handler resolves it (RETRY comes back here and returns to user mode to try the instruction again). With no handler anywhere the process ends,
/// as it always did, with `-1000 - kind`.
fn fault_or_exit(fault: &crate::arch::Fault) {
    raise_fault(ksys::exception::Fault {
        kind: fault.kind.abi_kind(),
        pc: fault.pc,
        address: fault.address,
        cause: fault.code,
    });
}

/// `fault_or_exit` for a fault already described (a PAGER fault, MM9, has the pager's status as its cause). **No `OBJ0`** (OLF2): the delivery
/// takes, one at a time, the process's `PROC`, each covering job's object, the thread's `THREAD` and the channel's object.
fn raise_fault(f: ksys::exception::Fault) {
    if deliver_fault(&f) {
        park_while_stopped();
    } else {
        // (the thread leaves its fault's path: its end and its process's teardown are a thread end's, with their own points)
        super::calls::fault_path(false);
        exit_process(abi::arch::fault::exit_code(f.kind));
    }
}

/// The delivery of `raise_fault`, with a call's context of its own (its section: what it releases, the waiters of the channel's object). True when a
/// level took it: the thread is stopped then. A frame of its own (KT13).
#[inline(never)]
fn deliver_fault(f: &ksys::exception::Fault) -> bool {
    let tid = thread::current();
    let Some(pid) = thread::own_part().map(|p| p.pid()) else {
        return false;
    };
    // (no section: the process is being torn down, or a thread killed while it waited for memory: the thread ends)
    // (the thread's own section when the heap has none, WN5; a thread with none out to give waits for one)
    let Ok(mut cx) = super::call::CallCx::new().or_else(|_| super::call::CallCx::own_or_patient())
    else {
        return false;
    };
    let delivered = offer_fault(cx.sec(), pid, tid, f);
    super::call::call_end(cx);
    super::wake::pay_dying();
    delivered
}

/// The offer to each level, in an epoch read section with interrupts off (the process's header and record). A frame of its own (KT13).
#[inline(never)]
fn offer_fault(
    sec: &mut kcore::observe::Section,
    pid: u64,
    tid: kcore::sched::Tid,
    f: &ksys::exception::Fault,
) -> bool {
    let shared = super::shared();
    let mut us = ksys::ProcCx { shared, sec };
    crate::irq::off(|| {
        let _pin = klock::kdomain::pin();
        // (P26, TTB3: the thread is stopped **before** the message is sent, in the hold that takes its room's slot, so a handler that reads it and
        // resolves it at once always finds the stop; a fault nobody takes lets the stop go again)
        let delivered =
            ksys::exception::deliver(&mut us, &mut kmem::lazy_jobs(), pid, tid, f, None);
        if !delivered {
            ksys::exception::unstop_thread(shared, tid);
        }
        delivered
    })
}

pub(super) fn status_ret(frame: &mut crate::trap::TrapFrame, s: Status) {
    frame.set_return(s.code() as i64 as u64, None, None);
}

/// After a call's body (WN5): what it woke on its thread's own section is woken before the preemption points and sleeps that may follow (the retries,
/// a need). A frame of its own, outside the body's: what is above the body is as deep as a kernel stack gets (KT13).
#[inline(never)]
fn wake_own(cx: Option<&mut super::call::CallCx>) {
    if let Some(cx) = cx {
        cx.wake_before_waiting();
    }
}

/// The call, then the retries a refusal for room or a walk's fence asks for (a frame of its own: KT13, the copies of the arguments the retries take).
#[inline(never)]
fn dispatch_and_retry(
    frame: &mut crate::trap::TrapFrame,
    n: usize,
    a: [u64; 6],
    mut cx: Option<&mut super::call::CallCx>,
) {
    dispatch_call(frame, n, a, cx.as_deref_mut());
    wake_own(cx.as_deref_mut());
    // (OMM4, owner answer 1: a call refused for room while a drain is pending helps the drain to the goal its refusal set, then is made again once, before
    // the reclaim pass below)
    if help_after_refusal(frame, n, a) {
        crate::irq::window();
        dispatch_call(frame, n, a, cx.as_deref_mut());
        wake_own(cx.as_deref_mut());
    }
    // (T321, OD153: a commit the machine refused is tried once more after one reclaim pass, with nothing held; T324: with swap attached, and the commit
    // refused for want of frames, again for each write that completes, until the commit is made or nothing more can be written out)
    let mut tries = 0u32;
    while tries < super::calls::SWAP_RETRIES
        && retry_after_reclaim(frame, n, &a, tries, cx.as_deref_mut())
    {
        tries = tries.saturating_add(1);
        // (KW1: a preemption point between two tries, whatever the room-making in between waited for)
        crate::irq::window();
        dispatch_call(frame, n, a, cx.as_deref_mut());
        wake_own(cx.as_deref_mut());
    }
    // (T335 C, OD283, OD284: a call a walk over a VMO's mappings held off was refused with nothing changed; the thread sleeps until that walk ends,
    // lending the walker its priority, and makes the call again, so the caller never sees it. NR1, MM9: so does a call that met a page of a pager's VMO that
    // nobody has supplied: its need names the page, the thread sleeps until the pager supplies or fails it, and the call is made again from its saved
    // arguments. One loop for every need, keyed on the need posted (`need_restart`). No cap: every round waits for an event, which is another call's progress and
    // bounded (KW1), the thread passes its preemption points meanwhile, and a kill ends it; a refusal after N rounds would only move the same loop into the caller)
    // (KSC6: a creating call refused for want of room that garbage may hold waits for a pass that began after the refusal, a bounded slice a round, and is made
    // again, so the caller sees QUOTA or NO_MEMORY only when such a pass freed nothing. It is in this loop, so that a call made again for room that then meets a need
    // is made again for that too)
    // (by the number alone, with a zero array: the arguments' own address taken costs the trap handler's frame 48 bytes, KT13)
    let makes_nothing = ksys::entry(n, &[0; 6]) == ksys::Entry::Nothing;
    loop {
        if need_restart(frame, makes_nothing, cx.as_deref_mut()) {
            dispatch_call(frame, n, a, cx.as_deref_mut());
            wake_own(cx.as_deref_mut());
            // (a call made again goes through the reclaim retries again too)
            let mut tries = 0u32;
            while tries < super::calls::SWAP_RETRIES
                && retry_after_reclaim(frame, n, &a, tries, cx.as_deref_mut())
            {
                tries = tries.saturating_add(1);
                crate::irq::window();
                dispatch_call(frame, n, a, cx.as_deref_mut());
                wake_own(cx.as_deref_mut());
            }
        } else if room_restart(frame, n, cx.as_deref_mut()) {
            dispatch_call(frame, n, a, cx.as_deref_mut());
            wake_own(cx.as_deref_mut());
        } else {
            break;
        }
    }
}

/// The context of a call that runs with no `OBJ0` (ORG4), made into `cx`; the call is refused (a process that is being torn down, no memory for its section) with the
/// status. What may be refused for memory here is `ksys::entry`'s to say (WN3, WN5): a call that sleeps runs on its thread's own section, and a call that
/// makes nothing runs there when the heap has no other. A frame of its own (KT13).
#[inline(never)]
fn begin_cx(n: usize, a: &[u64; 6], cx: &mut Option<super::call::CallCx>) -> Result<(), Status> {
    // (negative control `fault-wait-on-hart-section`: a wait takes the hart's section as any call does, and is refused at its entry when there is none)
    if ksys::entry(n, a) == ksys::Entry::Waits && !cfg!(feature = "fault-wait-on-hart-section") {
        *cx = super::call::CallCx::own();
        if cx.is_some() {
            return Ok(());
        }
        debug_assert!(false, "a user thread in a wait has its own section");
    }
    if free_of_obj0(n, a) || mem_route(n, a) {
        // (`debug_stat` 447, a `fault-alloc` kernel's test: the calling thread finds no section here)
        #[cfg(feature = "fault-alloc")]
        let made = if n != nr::DEBUG_STAT && crate::heap::faultalloc::no_section() {
            Err(Status::NoMemory)
        } else {
            super::call::CallCx::new()
        };
        #[cfg(not(feature = "fault-alloc"))]
        let made = super::call::CallCx::new();
        match made {
            Ok(made) => *cx = Some(made),
            Err(refused) => refused_at_entry(n, a, refused, cx)?,
        }
    }
    Ok(())
}

/// A call's context was refused at its entry: a call that makes nothing (`ksys::Entry::Nothing`, WN5) runs on its thread's own section, any other stays
/// refused. A frame of its own (KT13).
#[inline(never)]
#[cold]
fn refused_at_entry(
    n: usize,
    a: &[u64; 6],
    refused: Status,
    cx: &mut Option<super::call::CallCx>,
) -> Result<(), Status> {
    // (a `fault-alloc` kernel's `debug_stat` is the test's own control, the disarming among it: a hart with no spare must not refuse it)
    let control = cfg!(feature = "fault-alloc") && n == nr::DEBUG_STAT;
    // (negative control `fault-nothing-entry-refuses`: a call that makes nothing is refused for memory as any call is)
    if refused != Status::NoMemory
        || (!control
            && (ksys::entry(n, a) != ksys::Entry::Nothing
                || cfg!(feature = "fault-nothing-entry-refuses")))
    {
        return Err(refused);
    }
    *cx = super::call::CallCx::own();
    debug_assert!(
        cx.is_some(),
        "a user thread in a call that makes nothing has its own section"
    );
    if cx.is_some() {
        Ok(())
    } else {
        Err(refused)
    }
}

/// The end of a call that ran with no `OBJ0`: the growth of the caller's table settled under its `HT` (MM5, A8), then `call_end`. A frame of its own (KT13).
#[inline(never)]
fn end_cx(
    cx: &mut Option<super::call::CallCx>,
    settles: bool,
    growth: Option<&kcore::handle::Growth>,
) {
    if let Some(cx) = cx.take() {
        if settles {
            super::lifecycle::settle_handle_cell(growth, cx.ht(), cx.job);
        }
        super::call::call_end(cx);
    }
}

/// NR1: a need is consumed in the remake loop or nowhere (`need_restart` takes it for every refusal, `waits::need_wait_in_call` for a call that is not made again): a
/// call that returns to user mode with one still in its thread's record is a bug. In a build without assertions it is dropped, so that it never makes a later call
/// wait for a page that is not its own. (`n` is 0 for the hot path's cold ends, which name no call.) A frame of its own (KT13).
#[inline(never)]
pub(super) fn no_need_left(n: usize, frame: &crate::trap::TrapFrame) {
    if crate::vmofam::need_pending() {
        let left = crate::vmofam::take_need();
        debug_assert!(
            left.is_none(),
            "call {n} returned {} to user mode with a pager need unconsumed (NR1): {left:?}",
            frame.arg(10) as i64
        );
    }
}

/// A system call from user mode: the arguments, then the call's own path (each group a frame of its own, so that the largest of them, not
/// their sum, is on the stack: KT13, T289), then the charge for what it added to the caller's handle table.
pub(super) fn syscall(frame: &mut crate::trap::TrapFrame, after_quiet_sleep: bool) {
    let n = frame.arg(17) as usize;
    let began = crate::latency::syscall_begin(n);
    // (KSC4: the record of this process's table, not of every table: a table that grew elsewhere costs this call nothing. A `futex_wait` may have begun on the
    // quiet path and slept, and `cur_as` is then another thread's (arch trap.rs): it asks for no record, and it inserts no handle, so it settles nothing. A hot
    // call that slept and fell back (`after_quiet_sleep`: an `object_wait` or a `port_wait_many` ended by an interrupt or a mark, say) leaves `cur_as` the same way,
    // possibly a freed process's, and the call made again here reads no record either: its settle looks under the lock, as for a hart with no process)
    // (the calls that make no handle have none of their own to settle: a `thread_yield` (or a thread call the quiet path declined) that settled took a lock for another
    // thread's unsettled insert, which that thread's own call settles when it ends; the obj0-registry epic's hand-started smoke, run 48481987450: the old global lock and `HT` taken on
    // `THREAD_YIELD`, from here)
    // (a number the kernel does not know is refused BAD_SYSCALL, exactly as SYSCALLS.md says, whatever the caller's state: nothing of the registry is read, so no
    // context is made for it and no lock is taken; ORG4)
    if !nr::TABLE.iter().any(|&(_, m)| m == n) {
        UNKNOWN_CALLS.fetch_add(1, Ordering::Relaxed);
        reply(frame, fail(Status::BadSyscall));
        crate::latency::syscall_end(n, began);
        return;
    }
    let settles = call_settles(n);
    let growth = if settles && !after_quiet_sleep {
        running_growth()
    } else {
        None
    };
    let a = syscall_args(frame);
    // (ORG4: a call that runs with no `OBJ0` has a context of its own for its whole length, across the retries below; one that cannot have it (a process that is
    // being torn down, no memory for its section) is refused)
    let mut cx = None;
    if let Err(status) = begin_cx(n, &a, &mut cx) {
        reply(frame, fail(status));
        crate::latency::syscall_end(n, began);
        return;
    }
    dispatch_and_retry(frame, n, a, cx.as_mut());
    // (NR1: a need is consumed in the remake loop or nowhere: a call that returns with one still in its thread's record is a bug (`need_restart` takes it for
    // every refusal); in a build without assertions it is dropped here, as it never makes a later call wait for a page that is not its own)
    no_need_left(n, frame);
    // (ORG1: a call returns with its dying list empty, whatever the call: what a call outside the list that runs `notify` released (a handle closed on an error path,
    // a process started) is paid here, with no lock held, in slices with a window between them. One look at the thread's own words when there is nothing)
    if cx.is_some() {
        end_cx(&mut cx, settles, growth);
        crate::latency::syscall_end(n, began);
        return;
    }
    super::wake::pay_dying();
    debug_assert!(
        crate::thread::dying_get().is_quiet(),
        "a call returned to user mode with its dying list unpaid (ORG1)"
    );
    // (MM5) whatever this call added to the caller's handle table is charged to its job now, between calls, never in the middle of one
    if settles {
        settle_handle_table(growth);
    }
    crate::latency::syscall_end(n, began);
}

/// Did the call answer the refusal carrier with a need posted: a walk over a VMO's mappings held one of its pages off (the fence's need, `kcore::aspace::FENCE_PAGER`), a page
/// of a pager's VMO that nobody has supplied (NR1, MM9), a bounded look that ran out of budget, or another call in flight on the space (NR5)? Then wait for what
/// the need names (a walk's end, the pager's supply or failure, a preemption point, the call's end) and say whether to make the call again. The pager's failure
/// (PEER_CLOSED for a dead pager, the status the pager failed the page with) and an interrupt (INTERRUPTED, the flag taken) are the call's answer, with nothing of
/// it done; a kill ends the thread. A frame of its own (KT13).
///
/// A wait for a page, a walk or a REPLACE is as long as a program makes it, so the call gives its hart's section back first (`CallCx::park`: what it
/// collected is settled) and takes one again to be made again; refused it, the call, which has had no effect (NR1), answers NO_MEMORY. A call that
/// makes nothing stays on its thread's own section and is never refused (WN5).
#[inline(never)]
fn need_restart(
    frame: &mut crate::trap::TrapFrame,
    makes_nothing: bool,
    cx: Option<&mut super::call::CallCx>,
) -> bool {
    if !crate::vmofam::need_pending() {
        return false;
    }
    let Some(need) = crate::vmofam::take_need() else {
        return false;
    };
    // (NR9: the need decides, and the status is only its carrier: a call that answered anything but the carrier (`ksys::refuse`) is over, and a need it left is dropped, never
    // a reason to make a finished call again)
    if frame.arg(10) as i64 != i64::from(ksys::refuse().code()) {
        debug_assert!(
            false,
            "a call that was not refused left a pager need (NR9): {need:?}"
        );
        return false;
    }
    let sleeps = matches!(
        need.kind(),
        kcore::aspace::NeedKind::Page
            | kcore::aspace::NeedKind::Fence
            | kcore::aspace::NeedKind::SpaceOp { .. }
    );
    match cx {
        Some(cx) if sleeps => {
            let parked = cx.park();
            let again = wait_need_of_refused(frame, need);
            if again && !makes_nothing && cx.unpark(parked).is_err() {
                status_ret(frame, Status::NoMemory);
                return false;
            }
            again
        }
        _ => wait_need_of_refused(frame, need),
    }
}

/// The wait [`need_restart`] makes for `need`: whether to make the call again (else its answer is in the frame, or the thread is ending).
#[inline(always)]
#[allow(clippy::inline_always)]
fn wait_need_of_refused(
    frame: &mut crate::trap::TrapFrame,
    need: kcore::aspace::PagerNeed,
) -> bool {
    match need.kind() {
        // (NR7, NR9: a PI call's step found the word changing under every try: a preemption point, then the call again, until it settles; a kill ends the thread, an
        // interrupt answers INTERRUPTED and the deadline TIMED_OUT, each checked before the call is made again)
        kcore::aspace::NeedKind::Settle { deadline } => {
            crate::irq::window();
            match ksys::settle_step(
                deadline,
                super::lifecycle::killed_now().is_some(),
                super::lifecycle::take_interrupt,
                crate::thread::now_ns,
            ) {
                ksys::SettleStep::Again => true,
                ksys::SettleStep::Killed => false,
                ksys::SettleStep::End(status) => {
                    status_ret(frame, status);
                    false
                }
            }
        }
        // (the mark of a large call's own rounds: taken before the call returns, never reached)
        kcore::aspace::NeedKind::Stale => {
            debug_assert!(false, "a stale-tables mark reached the remake (NR9)");
            false
        }
        // (ASF1, OD291: a bounded look's budget ended and its cursor is kept in the family: a preemption point, nothing held, then the call again)
        kcore::aspace::NeedKind::Look => {
            crate::irq::window();
            // (a thread that was killed meanwhile does not make the call again, and the look its call kept in the family goes: the kill ends the thread on its
            // way out)
            if super::lifecycle::killed_now().is_some() {
                super::calls::look_abandon(need.vmo, need.page);
                return false;
            }
            true
        }
        // (NR5, OD419: an unmap, a protect or a REPLACE held off by another call in flight on the space: the thread sleeps until that call ends, lending it its
        // priority, and the call is made again, so the caller never sees the refusal. No cap, as the fence's: every round waits for a whole call, which is another
        // call's progress and bounded (KW1). An interrupt of the waiter answers INTERRUPTED, nothing of the call having happened; a kill ends the thread)
        kcore::aspace::NeedKind::SpaceOp { pid, token } => {
            match super::spaceop::wait(pid, token, true) {
                super::spaceop::Waited::Remake => true,
                super::spaceop::Waited::Interrupted => {
                    status_ret(frame, Status::Interrupted);
                    false
                }
                super::spaceop::Waited::Killed => false,
                super::spaceop::Waited::Own => {
                    status_ret(frame, Status::BadState);
                    false
                }
            }
        }
        kcore::aspace::NeedKind::Fence => super::fence::wait(need),
        // (NR1: the page is waited for with no lock held, and nothing the call did is undone: it changed nothing before it met the page. `Ok`: the page was
        // supplied (or the wait was cut short by a kill, which ends the thread), look again; `Err`: the pager's failure, or the interrupt that ended the wait)
        kcore::aspace::NeedKind::Page => match super::waits::pager_wait(need, true) {
            Ok(()) => super::lifecycle::killed_now().is_none(),
            Err(status) => {
                status_ret(frame, status);
                false
            }
        },
    }
}

/// The call's own path: the calls that take a path of their own, the direct calls, then the object calls (a frame of its own: KT13).
#[inline(never)]
fn dispatch_call(
    frame: &mut crate::trap::TrapFrame,
    n: usize,
    a: [u64; 6],
    cx: Option<&mut super::call::CallCx>,
) {
    match cx {
        // (OMM3: the memory calls keep their routes, `syscall_special` and `direct_call`, over the call's context)
        Some(cx) if mem_route(n, &a) => {
            if !syscall_special(frame, n, a, Some(&mut *cx)) {
                match direct_call(n, a, Some(&mut *cx)) {
                    Some(r) => reply(frame, r),
                    None => reply(frame, fail(Status::BadSyscall)),
                }
            }
        }
        Some(cx) => {
            free_object_call(cx, frame, n, a);
            // (a refusal that waits and makes the call again follows: `dispatch_and_retry`)
        }
        None => {
            if !syscall_special(frame, n, a, None) {
                match direct_call(n, a, None) {
                    Some(r) => reply(frame, r),
                    None => reply(frame, fail(Status::BadSyscall)),
                }
            }
        }
    }
}

/// The memory calls (OMM3, OMM0's list): they run with **no `OBJ0`** over the call's context (`call::CallCx`), on their own routes (`syscall_special`'s
/// `process_call` and LARGE `vmo_create`, `direct_call`'s `vmo_read`, `vmo_write` and `vmo_commit`). `pager_create_vmo` and `job_set_nonpaged`, which take
/// the object calls' route, are in [`free_of_obj0`].
#[inline(never)]
pub(super) fn mem_route(n: usize, a: &[u64; 6]) -> bool {
    match n {
        nr::VMO_READ
        | nr::VMO_WRITE
        | nr::VMO_READ_ASYNC
        | nr::VMO_READ_RESULT
        | nr::VMO_SET_CONTENT_SIZE
        | nr::STREAM_CREATE
        | nr::FILE_CREATE
        | nr::FILE_COPY
        | nr::VMO_CREATE_MAKER
        | nr::STREAM_READV
        | nr::STREAM_WRITEV
        | nr::STREAM_SEEK
        | nr::STREAM_SET_FLAGS
        | nr::VMO_COMMIT
        | nr::VMO_DECOMMIT
        | nr::VMO_SET_SIZE
        | nr::VMO_CREATE_CHILD
        | nr::VMO_SEAL
        | nr::PROCESS_MAP
        | nr::PROCESS_UNMAP
        | nr::PROCESS_PROTECT
        | nr::PROCESS_MAP_INFO
        | nr::PROCESS_CLONE_REGION
        | nr::PROCESS_SYNC_ICACHE
        | nr::RESOURCE_SWAP
        | nr::PAGER_CREATE
        | nr::PAGER_SUPPLY
        | nr::PAGER_FAIL
        | nr::PAGER_ATTACH_GRANTS
        | nr::PAGER_GRANT
        | nr::PAGER_REVOKE
        | nr::PAGER_FAIL_GRANT
        | nr::PAGER_WRITEBACK_FAIL
        | nr::PAGER_QUERY_DIRTY
        | nr::PAGER_WRITEBACK_BEGIN
        | nr::PAGER_WRITEBACK_DONE
        | nr::SWAP_ATTACH
        | nr::SWAP_DONE => true,
        nr::VMO_CREATE => a[2] & abi::vmo_flags::LARGE != 0,
        _ => false,
    }
}

/// The calls that commit memory the machine may refuse (`NO_MEMORY`, not `QUOTA`: that is the job's) and that change nothing when they are refused: the
/// pages to make room for (T321, OD251). `vmo_create` of a LARGE VMO takes its own path (a block at a time) and is not one.
fn commit_pages(n: usize, a: [u64; 6]) -> Option<u64> {
    let bytes = match n {
        // (NR10: a futex call's refusal is the fault of its word's page, which it makes before it queues or changes anything: one page of room)
        nr::FUTEX_WAIT | nr::FUTEX_LOCK_PI | nr::FUTEX_UNLOCK_PI | nr::FUTEX_REQUEUE => 1,
        nr::VMO_CREATE if a[2] & abi::vmo_flags::LARGE == 0 => a[0],
        nr::VMO_COMMIT => a[2],
        nr::VMO_CREATE_CHILD | nr::FILE_COPY => a[2],
        nr::VMO_SET_SIZE => a[1],
        // (T324: a kernel copy that faults a page in under a machine out of frames; it rewrites or rereads the same bytes if it is tried again)
        nr::VMO_WRITE | nr::VMO_READ if kcore::swap::on() => a[3],
        _ => return None,
    };
    Some(bytes.div_ceil(kcore::frame::PAGE_SIZE))
}

/// The calls besides `commit_pages`'s list, the LARGE and DMA `vmo_create` and the creating calls whose refusal for want of room (QUOTA or NO_MEMORY) helps a
/// pending drain (OMM4, ODV1 1.4 exception 2): each charges the job's pages, kernel bytes or the machine's commit, which a drained VMO gives back, and each
/// changes nothing when it is refused (SYSCALLS.md: "Nothing changes on an error"; a `vmo_read` or `vmo_write` refused part-way rereads or rewrites the same
/// bytes), so making it again once is the call made after the room came back. A `fork` is made of them (`process_create`, `process_clone_handles`,
/// `process_clone_region`'s SNAPSHOT charge, `process_map`, `process_start`): a `fork` right after a `munmap` of a large mapping is refused only when the
/// memory is not there once the drain has run (the ctest `fork limit`, red smoke 48930398038). Not in it: `pager_supply` (a refusal may come after some
/// pages moved), the IPC calls (their room, IPC bytes, is not what a drain gives back), and `process_unmap` and `process_protect` (a region split's record
/// only; they answer at once, as SYSCALLS.md's `handle_close` says of every call not named there).
fn room_refusal_helps(n: usize) -> bool {
    matches!(
        n,
        nr::VMO_READ
            | nr::VMO_WRITE
            | nr::PROCESS_CREATE
            | nr::PROCESS_MAP
            | nr::PROCESS_START
            | nr::PROCESS_CLONE_REGION
            | nr::PROCESS_CLONE_HANDLES
            | nr::THREAD_SPAWN
            | nr::JOB_CREATE
    )
}

/// The call was refused for want of room (QUOTA or NO_MEMORY) while a drain of dying VMOs is pending (OMM4, owner answer 1; amendment (e) exception 2: a
/// creating call helps a background thread only when short of room): a call of `commit_pages`'s list, a LARGE or DMA `vmo_create` (their room is what a
/// drain gives back, the pages or the DMA backstop's), a creating call (`is_creating`) or a call of `room_refusal_helps`'s list helps the drain
/// (`vmofam::help_drain`: units run here, a sleep on the memory worker's completion for the units other harts run, to the goal the refusal set), and says
/// whether the call is to be made again (once). Nothing is held here. A frame of its own (KT13).
#[inline(never)]
fn help_after_refusal(frame: &crate::trap::TrapFrame, n: usize, a: [u64; 6]) -> bool {
    let status = frame.arg(10) as i64;
    if status != i64::from(Status::NoMemory.code()) && status != i64::from(Status::Quota.code()) {
        return false;
    }
    let room_call = commit_pages(n, a).is_some()
        || n == nr::VMO_CREATE
        || n == nr::VMO_CREATE_DMA_IN
        || is_creating(n)
        || room_refusal_helps(n);
    // (the test kernels' forced refusal of `vmo_commit`, `debug_stat` 375, is for the reclaim pass and its retry: no help, which would make the retry succeed first)
    let me = (thread::current() as u64).wrapping_add(1);
    if FORCED_REFUSAL.load(Ordering::Relaxed) == me
        && FORCED_REFUSAL
            .compare_exchange(me, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        return false;
    }
    room_call && crate::vmofam::help_drain(help_stop)
}

/// The call was refused for the machine's limit (OD153): run one reclaim pass sized from the request and say whether it dropped any page, so that the
/// caller tries the call once more (`tries`: the retries so far; with swap attached and the refusal for want of frames, later ones wait for a write each).
/// Nothing is held here. A frame of its own (KT13).
#[inline(never)]
fn retry_after_reclaim(
    frame: &crate::trap::TrapFrame,
    n: usize,
    a: &[u64; 6],
    tries: u32,
    cx: Option<&mut super::call::CallCx>,
) -> bool {
    if frame.arg(10) as i64 != i64::from(Status::NoMemory.code()) {
        return false;
    }
    let Some(pages) = commit_pages(n, *a) else {
        return false;
    };
    // (what the machine lacks, as the pressure cell last saw it: the request less the memory available, and a little over it for the leaves of the page
    // index the commit also pays for (a hundred and twenty-eighth of the pages) and what the cell's reading lags by; at least a batch, so that a refusal
    // for want of something else, a heap frame or an index leaf, still makes room. There is one pass and one retry (OD153): the pass takes enough that the
    // retry is not likely to fail on the margin)
    let want = pages
        .saturating_sub(crate::ledger::PRESSURE.commit_available())
        .saturating_add(pages / 128)
        .saturating_add(64)
        .clamp(kcore::reclaim::IDLE_BATCH, kcore::reclaim::PASS_MAX_PAGES);
    // (the one pass and the one retry; with no swap attached, that is all)
    if tries == 0
        && super::calls::reclaim_pass(
            want,
            kcore::reclaim::PASS_MAX_STEPS,
            super::calls::Between::Window,
        ) > 0
    {
        return true;
    }
    // (T324: writing pages out cures a want of frames, not a want of commit: a refusal with the commit room there is the frames')
    if !kcore::swap::on() || crate::ledger::PRESSURE.room() < pages {
        return false;
    }
    // (the write is the swap pager's to complete: as long as it likes, so the call holds no section of its hart's through it. Refused one after, the
    // call's own refusal for memory stands)
    let Some(cx) = cx else {
        return super::calls::swap_make_room(want, true);
    };
    let parked = cx.park();
    let again = super::calls::swap_make_room(want, true);
    again && cx.unpark(parked).is_ok()
}

/// The six argument registers of a system call.
fn syscall_args(frame: &crate::trap::TrapFrame) -> [u64; 6] {
    [
        frame.arg(10),
        frame.arg(11),
        frame.arg(12),
        frame.arg(13),
        frame.arg(14),
        frame.arg(15),
    ]
}

/// The calls that end the thread, answer in the frame themselves or take a path of their own (the device-domain calls, the process table);
/// false for any other call.
#[inline(never)]
fn syscall_special(
    frame: &mut crate::trap::TrapFrame,
    n: usize,
    a: [u64; 6],
    cx: Option<&mut super::call::CallCx>,
) -> bool {
    match n {
        nr::THREAD_YIELD => {
            status_ret(frame, Status::Ok);
            thread::yield_now();
        }
        // (T318) a LARGE VMO is made a 2 MiB block at a time, each under its own locks with a switch point between (OMM3: over the call's context; its end
        // runs `notify`)
        nr::VMO_CREATE if a[2] & abi::vmo_flags::LARGE != 0 => {
            let r = match cx {
                Some(cx) => vmo_create_large_call(cx, a),
                None => fail(Status::BadState),
            };
            reply(frame, r);
        }
        nr::PROCESS_EXIT => exit_process(a[0] as i32),
        nr::THREAD_EXIT => leave(a[0] as i32, false),
        nr::PROCESS_CREATE
        | nr::RESOURCE_SWAP
        | nr::PROCESS_SELF
        | nr::THREAD_SELF
        | nr::PROCESS_MAP
        | nr::PROCESS_UNMAP
        | nr::PROCESS_PROTECT
        | nr::PROCESS_MAP_INFO
        | nr::PROCESS_SYNC_ICACHE
        | nr::VMO_DECOMMIT
        | nr::VMO_SET_SIZE
        | nr::VMO_CREATE_CHILD
        | nr::FILE_COPY
        | nr::VMO_SEAL
        | nr::PROCESS_CLONE_REGION
        | nr::PROCESS_CLONE_HANDLES
        | nr::PROCESS_START
        | nr::PROCESS_KILL
        | nr::PROCESS_SUSPEND
        | nr::PROCESS_RESUME
        | nr::THREAD_SPAWN
        | nr::OBJECT_GET_INFO
        | nr::OBJECT_SET_NAME
        | nr::THREAD_INTERRUPT
        | nr::THREAD_SUSPEND
        | nr::THREAD_RESUME
        | nr::THREAD_READ_STATE
        | nr::THREAD_WRITE_STATE
        | nr::PAGER_CREATE
        | nr::PAGER_SUPPLY
        | nr::PAGER_FAIL
        | nr::PAGER_ATTACH_GRANTS
        | nr::PAGER_GRANT
        | nr::PAGER_REVOKE
        | nr::PAGER_FAIL_GRANT
        | nr::PAGER_WRITEBACK_FAIL
        | nr::SWAP_ATTACH
        | nr::SWAP_DONE
        | nr::PAGER_QUERY_DIRTY
        | nr::PAGER_WRITEBACK_BEGIN
        | nr::PAGER_WRITEBACK_DONE => {
            // (T257: none of these runs in class N. `exception_resume`, `thread_resume` and `pager_fail` allocate nothing (`ksys/tests/allocfail.rs`
            // counts them), and what `exception_resume` refills afterwards is best effort; `pager_supply` is reportable, NO_MEMORY for a page index
            // leaf it cannot have, as SYSCALLS.md says; the creating and mapping calls are reportable)
            // (OMM3: a memory call has its context, and its end runs `notify`)
            let memory = cx.is_some();
            let r = process_call(n, a, cx);
            if !memory {
                notify();
            }
            reply(frame, r);
        }
        _ => return false,
    }
    true
}

/// The calls that are one function each and reply with what it returns; `None` for any other call.
#[inline(never)]
fn direct_call(n: usize, a: [u64; 6], cx: Option<&mut super::call::CallCx>) -> Option<Reply> {
    let r: Reply = match (n, cx) {
        // (OMM3: over the call's context, with no `OBJ0`)
        (nr::VMO_READ | nr::VMO_WRITE, Some(cx)) => vmo_rw_call(cx, n == nr::VMO_WRITE, a),
        (nr::VMO_COMMIT, Some(cx)) => vmo_commit_call(cx, a),
        (nr::VMO_READ_ASYNC, Some(cx)) => super::calls::vmo_read_async_call(cx, a),
        (nr::VMO_READ_RESULT, Some(cx)) => vmo_read_result_call(cx, a),
        // (STR1: streams and the content size, with no `OBJ0`: the family's sections and the holds of `stream.rs`)
        (nr::VMO_SET_CONTENT_SIZE, Some(cx)) => super::stream::set_size_call(cx, a),
        (nr::STREAM_CREATE, Some(cx)) => super::calls::stream_create_call(cx, a),
        (nr::FILE_CREATE, Some(cx)) => super::calls::file_create_call(cx, a),
        (nr::VMO_CREATE_MAKER, Some(cx)) => super::calls::vmo_create_maker_call(cx, a),
        (nr::STREAM_READV | nr::STREAM_WRITEV, Some(cx)) => {
            super::stream::xfer_call(cx, n == nr::STREAM_WRITEV, a)
        }
        (nr::STREAM_SEEK | nr::STREAM_SET_FLAGS, Some(cx)) => {
            super::calls::stream_word_call(cx, n == nr::STREAM_SEEK, a)
        }
        (_, Some(_)) => return None,
        (n, None) => return direct_call_legacy(n, a),
    };
    Some(r)
}

/// `direct_call`'s calls that keep their sections (a frame of its own: KT13).
#[inline(never)]
fn direct_call_legacy(n: usize, a: [u64; 6]) -> Option<Reply> {
    let r: Reply = match n {
        nr::FUTEX_WAIT => futex_wait(a),
        nr::FUTEX_LOCK_PI => futex_lock_pi(a),
        nr::FUTEX_UNLOCK_PI => futex_unlock_pi(a),
        nr::FUTEX_REQUEUE => futex_requeue(a),
        nr::FUTEX_WAKE if a[2] & abi::futex_flags::SHARED != 0 => futex_wake_full(a),
        nr::FUTEX_WAKE => {
            // (the quiet path of the trap handler takes this call when it can; this is the same code on the full path)
            // (OSP5 item 3: the caller's process with no lock: the hart's publication, or the thread's own record)
            let pid = super::own_pid().unwrap_or(0);
            futex_wake(pid, a)
        }
        _ => return None,
    };
    Some(r)
}

/// The request the call just read (`channel_read`) was sent by a thread blocked in `channel_call`: it lends its priority to the calling thread, the one that
/// read the request (L22). Skipped for a caller whose call has ended (its request stayed queued after a timeout). The request's reply id (0 for a message that
/// is no call's), which the read returns in `a3` (CALL2).
fn lend_to_reader(lent: Option<kcore::ipc::CallTag>) -> u64 {
    let Some(tag) = lent else {
        return 0;
    };
    let me = thread::current();
    // (DC1: the check that the call is still the caller's and the edge are one take of the graph's lock; the caller's end of the call clears its call
    // and revokes in one take too (`pi_call_end`), so a donation cannot outlive the call it was made for)
    thread::pi_donate_for_call(tag.tid as Tid, tag.call_no, me);
    tag.id
}

pub(super) fn reply(frame: &mut crate::trap::TrapFrame, r: Reply) {
    // (NR9: a need posted is the remake's, and the refusal that posted it answers the carrier (`ksys::refuse`); any other answer with a need still in the thread's
    // record is a call that forgot to consume it)
    debug_assert!(
        matches!(&r, Err((s, _, _)) if *s == ksys::refuse()) || !crate::vmofam::need_pending_mine(),
        "a call answered with a pager need unconsumed (NR9)"
    );
    match r {
        Ok((a1, a2)) => frame.set_return(0, a1, a2),
        Err((s, a1, a2)) => frame.set_return(s.code() as i64 as u64, a1, a2),
    }
}

pub(super) type ReplyErr = (Status, Option<u64>, Option<u64>);
pub(super) type Reply = Result<(Option<u64>, Option<u64>), ReplyErr>;

pub(super) fn fail(s: Status) -> Reply {
    Err((s, None, None))
}

/// The calls that create the objects a pass can free room from (the six the old `sweep_before_create` knew): a refusal of one for want of room waits for a
/// pass (`room_restart`), and each is a trigger of the threshold.
fn is_creating(n: usize) -> bool {
    matches!(
        n,
        nr::CHANNEL_CREATE
            | nr::EVENT_CREATE
            | nr::CLOCK_CREATE
            | nr::SOCKET_CREATE
            | nr::PORT_CREATE
            | nr::INTERRUPT_CREATE
            | nr::TIMER_CREATE
    )
}

/// A creating call was refused for want of room (QUOTA or NO_MEMORY): wait for a pass that began after the refusal, then make the call again (KSC6, OD297
/// layer 4, KERNEL-V1-SPEC 4.6; the pattern of `need_restart`, OD284). Each round does **at most one bounded slice** of the pass (it begins the pass if none runs: the
/// collector may be at its background priority behind busier threads, and the work is lent by the waiter, `collector::help`), passes a preemption point (KW1) and
/// goes back to the call. `Registry::room_step` says when the refusal stands: a pass that began after it has ended and freed nothing, or nothing was dropped
/// since a pass began; a refusal that is not for room (a full handle table, a policy) is answered at once. False when the call is answered or the thread was killed.
/// A frame of its own (KT13).
#[inline(never)]
fn room_restart(
    frame: &crate::trap::TrapFrame,
    n: usize,
    cx: Option<&mut super::call::CallCx>,
) -> bool {
    let status = frame.arg(10) as i64;
    if !is_creating(n)
        || (status != i64::from(Status::Quota.code())
            && status != i64::from(Status::NoMemory.code()))
    {
        return false;
    }
    // (the decision was made in the section that refused the call: the shortage the admission noted and the pass counts it was judged against are that
    // section's, whatever other harts did meanwhile. ORG4: it is kept in the call's own context, which lives as long as the retry loop; a call that has no
    // context answers at once)
    let Some(cx) = cx else {
        return false;
    };
    if !core::mem::take(&mut cx.room.wait) {
        return false;
    }
    // (what the slice destroyed, the pages of a VMO and a peer's waiters, is paid on the call's own section, HR2)
    cx.help_collector();
    // (KW1: a preemption point between two rounds; a thread that was killed meanwhile does not make the call again)
    crate::irq::window();
    super::lifecycle::killed_now().is_none()
}

/// A creating call of the free path (ORG4): `room_decide` over the call's own context. The call's own `short` note and wait decide.
#[inline(never)]
fn room_decide_cx(cx: &mut super::call::CallCx, r: &Reply) {
    let refused = matches!(r, Err((Status::Quota | Status::NoMemory, _, _)));
    let short = cx.sec().take_short();
    if !refused {
        cx.room = kcore::object::RoomWait::default();
        return;
    }
    let mut w = cx.room;
    w.wait = cx.objs().room_step(&mut w, short) == kcore::object::RoomStep::Wait;
    cx.room = if w.wait {
        w
    } else {
        kcore::object::RoomWait::default()
    };
}

/// The calls that run with **no `OBJ0`** (ORG4, the plan's `free_of_obj0`): by call number, the only routing change. Each runs [`dispatch_view`] over the
/// call's context. A call that is not here keeps its section until the ticket that owns it takes it out (OMM3, ODV2, ODV3, OLF1 to OLF4 add theirs).
#[inline(never)]
pub(super) fn free_of_obj0(n: usize, a: &[u64; 6]) -> bool {
    match n {
        nr::HANDLE_DUPLICATE
        | nr::HANDLE_REPLACE
        | nr::HANDLE_CLOSE
        | nr::OBJECT_SIGNALS
        | nr::TIMER_CREATE
        | nr::TIMER_SET
        | nr::TIMER_CANCEL
        | nr::TIMER_TAKE
        | nr::CLOCK_CREATE
        | nr::CLOCK_SET
        | nr::SOCKET_CREATE
        | nr::SOCKET_WRITE
        | nr::SOCKET_WRITEV
        | nr::SOCKET_READ
        | nr::SOCKET_READV
        | nr::SOCKET_SHUTDOWN
        | nr::CHANNEL_CREATE
        | nr::CHANNEL_WRITE
        | nr::CHANNEL_READ
        | nr::CHANNEL_REPLY
        // (KLIM6: this end's inbound capacity: the end looked up with no lock, then the pair's locks in one take, `ipc::channel_set_capacity`)
        | nr::CHANNEL_SET_CAPACITY
        // (IPK2: the same for a socket end, in pages)
        | nr::SOCKET_SET_CAPACITY
        // (T410: this end's low-water mark: the same shape)
        | nr::SOCKET_SET_WATERMARK
        | nr::EVENT_CREATE
        | nr::OBJECT_SIGNAL
        | nr::OBJECT_SIGNAL_PEER
        | nr::PORT_CREATE
        | nr::PORT_BIND
        | nr::PORT_UNBIND
        | nr::PORT_REARM
        | nr::PORT_QUEUE
        | nr::MEMORY_PRESSURE_CREATE
        | nr::OBJECT_WAIT
        | nr::OBJECT_WAIT_BYTES
        | nr::PORT_WAIT_MANY
        | nr::CHANNEL_CALL
        | nr::CHANNEL_CALL_RESUME
        | nr::CHANNEL_REPLY_WAIT
        | nr::THREAD_SUSPEND
        | nr::THREAD_RESUME
        | nr::THREAD_INTERRUPT
        // (ODV2: a wired source's and a vector's acknowledgement and `interrupt_deliver_here`, over the call's view)
        | nr::INTERRUPT_ACK
        | nr::INTERRUPT_DELIVER_HERE
        // (ODV3: the device calls, `interrupt_create`, `resource_dtb` and the physical VMO: over the call's context, each object under its own lock)
        | nr::IODOMAIN_CREATE
        | nr::IODOMAIN_MAP
        | nr::IODOMAIN_UNMAP
        | nr::IODOMAIN_DESTROY
        | nr::IODOMAIN_FAULT_READ
        | nr::IODOMAIN_GRANT_VECTOR
        | nr::VMO_CREATE_DMA_IN
        | nr::VMO_CREATE_PHYSICAL
        | nr::INTERRUPT_CREATE
        | nr::RESOURCE_DTB
        | nr::DEBUG_WRITE => true,
        // (OLF1: the process and thread calls, `proccalls`; every topic of `object_get_info` and every `object_set_name`, a process's included)
        nr::PROCESS_CREATE
        | nr::PROCESS_START
        | nr::PROCESS_SELF
        | nr::THREAD_SELF
        | nr::PROCESS_CLONE_HANDLES
        | nr::PROCESS_SUSPEND
        | nr::PROCESS_RESUME
        | nr::THREAD_SPAWN
        | nr::OBJECT_GET_INFO
        | nr::OBJECT_SET_NAME => true,
        // (OLF4: `job_create` and `job_set_limits` over the call's context, each job under its own lock; the placement policy, an atomic word)
        nr::JOB_CREATE | nr::JOB_SET_LIMITS | nr::SYSTEM_SET_PLACEMENT => true,
        // (OLF4: the hart calls: the resource looked up with no lock)
        nr::HART_SET_ONLINE | nr::HART_INFO | nr::SYSTEM_SUSPEND => true,
        // (OLF4: the scheduling limits and `job_kill`)
        nr::THREAD_SET_SCHED | nr::JOB_SET_SCHED | nr::JOB_KILL => true,
        // (OLF4: the exception channels and the decision about an exception)
        nr::PROCESS_EXCEPTION_CHANNEL | nr::JOB_EXCEPTION_CHANNEL | nr::EXCEPTION_RESUME => true,
        // (ODL1: `debug_stat`, every selector: each reads atomics or takes the locks of what it looks at)
        nr::DEBUG_STAT => true,
        // (a LARGE VMO is `syscall_special`'s, over the call's context: `mem_route`, OMM3)
        nr::VMO_CREATE => a[2] & abi::vmo_flags::LARGE == 0,
        // (OMM3, X2: the two memory calls that take the object calls' route)
        nr::PAGER_CREATE_VMO | nr::JOB_SET_NONPAGED => true,
        _ => false,
    }
}

/// Does `h` name a process in the caller's table (or can the caller's table not be read)? Asked with no lock: the table's header in an epoch read section. A
/// process's name is kept in the process's own object, which the process table says (`ProcTable`), so `object_set_name` and the NAME topic of a process run
/// over the process table (`proccalls`); handle 0 names the calling thread. The answer is the call's choice of path and is not held: a handle another thread of the process
/// replaces between this look and the call's own resolution is a race the program made, and the call then names what the handle names at its own look (a process
/// named through a handle that was no process when the path was chosen has its name kept on that object, not on the process's own).
#[inline(never)]
pub(super) fn names_a_process(h: u64) -> bool {
    if h == 0 {
        return false;
    }
    let (Some(pid), Some(reg)) = (super::own_pid(), super::registry()) else {
        return true;
    };
    let was = crate::irq::save_and_disable();
    let r = {
        let pin = klock::kdomain::pin();
        match super::proc_head(pid, &pin) {
            Some(head) => {
                let handles = ksys::Handles::new(head.handles_in(&pin));
                ipc::resolve_with(reg, &handles, Handle(h), None, Rights::NONE, |obj| {
                    matches!(obj, ipc::KObj::Process(_))
                })
                .map(|(_, is)| is)
                .unwrap_or(false)
            }
            None => true,
        }
    };
    crate::irq::restore(was);
    r
}

/// The thread a thread call names (`ksys::thread_target`'s checks over the call's context): handle 0 is the calling thread; else the handle (kind THREAD, rights
/// `MANAGE`) resolved in the caller's table (its `HT`) and the target live: its part is in the table of parts, of that process, and has not ended. A frame of its
/// own (KT13).
#[inline(never)]
fn thread_named_free(cx: &mut super::call::CallCx, h: u64) -> Result<(Tid, u64), Status> {
    if h == 0 {
        return Ok((thread::current(), super::own_pid().ok_or(Status::BadState)?));
    }
    let (pid, tid) = {
        let (mut objs, caller) = cx.split();
        let _ht = super::htlocks::TableLocks::of_cell(caller.handles);
        let handles = ksys::Handles::new(caller.handles);
        let _pin = klock::kdomain::pin();
        let v = objs.view();
        kcore::ipc::hot::thread_of(&v, &handles, Handle(h), abi::rights::Rights::MANAGE)?
    };
    let tid = tid.ok_or(Status::BadState)?;
    if ksys::part::with_part(&thread::KERNEL_PARTS, tid, |p| p.pid() == pid) == Some(true) {
        Ok((tid, pid))
    } else {
        Err(Status::BadState)
    }
}

/// SUSPENDED and STOPPED_AT_USER raised or lowered on a thread's object (the target's own `THREAD` held by the caller of this closure's user), the wakes made at the call's end.
#[inline(never)]
fn set_stop_free(
    cx: &mut super::call::CallCx,
    obj: kcore::object::ObjId,
    words: kcore::suspend::Words,
) {
    let _pin = klock::kdomain::pin();
    let mut objs = cx.objs();
    let mut v = objs.view();
    kcore::ipc::hot::thread_set_stop(&mut v, obj, words);
}

/// `thread_suspend`, `thread_resume` and `thread_interrupt` with no `OBJ0` (ORG4; TTB3): the target's own `THREAD` for the count, the thread object's own lock for
/// SUSPENDED, the process's attention word moved and the harts that run a thread of it kicked (KSC2); the wakes at the call's end.
#[inline(never)]
fn thread_call_free(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    let (tid, pid) = thread_named_free(cx, a[0]).map_err(|e| (e, None, None))?;
    match n {
        nr::THREAD_INTERRUPT => {
            if thread::interrupt_thread(tid) {
                Ok((None, None))
            } else {
                Err((Status::BadState, None, None))
            }
        }
        nr::THREAD_SUSPEND => thread_suspend_free(cx, tid, pid, a[1]),
        _ => thread_resume_free(cx, tid, pid, a[1]),
    }
}

/// `thread_suspend` of `tid` (process `pid`) with no `OBJ0` (a frame of its own: KT13).
#[inline(never)]
fn thread_suspend_free(cx: &mut super::call::CallCx, tid: Tid, pid: u64, flags: u64) -> Reply {
    let at_user = ksys::suspend_flags(flags).map_err(|e| (e, None, None))?;
    let parked = ksys::part_suspend(
        &thread::KERNEL_PARTS,
        tid,
        pid,
        at_user,
        &mut |obj, words| set_stop_free(cx, obj, words),
    )
    .map_err(|e| (e, None, None))?;
    // (KSC2: the suspend's marks are made; the word of the thread's process moves, and the harts that run a thread of it are kicked)
    if let Some(sp) = super::proc_space(pid) {
        crate::smp::raise_attention(sp.attention(), pid, true, || ());
    }
    if !parked && !at_user {
        // (OLF4: the target raises SUSPENDED itself at its stop point. One blocked in a call is woken to its wait's head; one that has not blocked yet
        // sees the flag there, after it prepares, so the wake is not needed for it; one running user code is kicked above. SGN1: `AT_USER` wakes
        // nobody, a sleeper parks when its call ends)
        super::wake::wake_id(tid);
    }
    Ok((None, None))
}

/// `thread_resume` of `tid` (process `pid`) with no `OBJ0` (a frame of its own: KT13).
#[inline(never)]
fn thread_resume_free(cx: &mut super::call::CallCx, tid: Tid, pid: u64, flags: u64) -> Reply {
    let at_user = ksys::suspend_flags(flags).map_err(|e| (e, None, None))?;
    let r = ksys::part_resume(
        &thread::KERNEL_PARTS,
        tid,
        pid,
        at_user,
        &mut |obj, words| set_stop_free(cx, obj, words),
    )
    .map_err(|e| (e, None, None))?;
    if let kcore::suspend::Resumed::Running { wake: true, .. } = r {
        super::wake::wake_id(tid);
    }
    Ok((None, None))
}

/// The calls that sleep, over the call's own context (the wait protocol), and the thread calls: `None` for any other call (a frame of its own: KT13).
#[inline(never)]
fn sleeping_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Option<Reply> {
    match n {
        nr::OBJECT_WAIT => Some(super::waits::object_wait(cx, a)),
        nr::OBJECT_WAIT_BYTES => Some(super::waits::object_wait_bytes(cx, a)),
        nr::PORT_WAIT_MANY => Some(super::waits::port_wait_many(cx, a)),
        nr::CHANNEL_CALL => Some(super::waits::channel_call(cx, a)),
        nr::CHANNEL_CALL_RESUME => Some(super::waits::channel_call_resume(cx, a)),
        nr::CHANNEL_REPLY_WAIT => Some(super::waits::channel_reply_wait(cx, a)),
        nr::THREAD_SUSPEND | nr::THREAD_RESUME | nr::THREAD_INTERRUPT => {
            Some(thread_call_free(cx, n, a))
        }
        _ => None,
    }
}

/// The call as it is run and its staged bytes: a big `socket_writev` whose bytes were gathered before any lock is the plain write of them (the same ledger call, the same checks
/// and errors); any other call stages as `stage_in` says (a frame of its own: KT13).
#[inline(never)]
fn stage_call(n: usize, a: [u64; 6]) -> (usize, [u64; 6], Option<ksys::Staged>) {
    match n {
        nr::SOCKET_WRITEV => match stage_vec_in(a) {
            Some((flags, total, st)) => (
                nr::SOCKET_WRITE,
                [a[0], 0, total as u64, flags, 0, 0],
                Some(st),
            ),
            None => (n, a, None),
        },
        _ => (n, a, stage_in(n, a)),
    }
}

/// The call over the caller's context, and the copy and commit of a big read (OD161) that follow it, repeated until the commit answers (a frame of its own: KT13).
#[inline(never)]
pub(super) fn dispatch_free(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Reply {
    // (a big `socket_writev` whose bytes were gathered before any lock is the plain write of them: the same ledger call, the same checks and errors)
    let (n, a, mut staged) = stage_call(n, a);
    loop {
        let mut deferred = None;
        let result = dispatch_view(cx, n, a, staged.take(), (&mut deferred, lent));
        let Some(d) = deferred else {
            break result;
        };
        // (the claim's wakes, before the yield a chaos kernel makes here and the preemption points of the copy)
        cx.wake_before_waiting();
        crate::chaos::point(crate::chaos::Point::CopyOut);
        if let Some(r) = finish_read_free(cx, d, lent) {
            break r;
        }
        cx.window();
    }
}

/// The object calls' route: the call over the caller's context, the copy of a big read after it (OD161), the lend of the reader's priority, the reply.
/// The wakes, the bindings' end and the payment of the destructions are the call's end (`call::call_end`), after the reply is in the frame.
#[inline(never)]
fn free_object_call(
    cx: &mut super::call::CallCx,
    frame: &mut crate::trap::TrapFrame,
    n: usize,
    a: [u64; 6],
) {
    if let Some(r) = sleeping_call(cx, n, a) {
        reply(frame, r);
        if matches!(n, nr::CHANNEL_CALL | nr::CHANNEL_CALL_RESUME) {
            // (CALL3: the id of the call this one kept, or 0)
            frame.set_a3(thread::take_kept());
        }
        return;
    }
    // (L22, DC1: the `channel_call` request a read took, returned by the read itself)
    let mut lent = None;
    let result = dispatch_free(cx, n, a, &mut lent);
    let ok = result.is_ok();
    reply(frame, result);
    match n {
        // (the request's reply id, in `a3`, for a read that succeeded: 0 for a plain message and for every refusal)
        nr::CHANNEL_READ => frame.set_a3(if ok { lend_to_reader(lent) } else { 0 }),
        // (CALL2: the reply is staged in the call's record; the priority its reader was lent goes back)
        nr::CHANNEL_REPLY => {
            if let (Some(tag), true) = (lent, ok) {
                thread::pi_call_replied(tag.tid as Tid, tag.call_no);
            }
        }
        _ => {}
    }
}

/// The object calls over the call's context (ORG4): the `ksys` entry points over the registry (shared, with the call's own section), the caller's
/// table from the process's header, and a ledger that is entered lazily. The caller's table is taken (its `HT`) for a call that changes it, before anything
/// that comes after `HT` in the order; a lookup takes none.
pub(super) fn dispatch_view(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Reply {
    let creating = is_creating(n);
    if creating {
        // (KSC6: a refusal an earlier call noted does not count for this one; K25: the note is the call's own)
        cx.sec().clear_short();
    }
    let r = match ksys::wide_argument_error(n, &a) {
        Some(status) => fail(status),
        None => dispatch_view_routed(cx, n, a, staged, out),
    };
    if creating {
        room_decide_cx(cx, &r);
    }
    // (KSC6, the threshold trigger: when garbage may have piled up the collector is asked, here, by the call that made the object; it does no sweep work)
    if super::collector::triggers(n, creating, status_of(&r)) {
        super::collector::kick();
    }
    if matches!(n, nr::TIMER_SET | nr::TIMER_TAKE) {
        // (OF1; `timer_take` re-homes a periodic timer here: arm this hart's hardware timer again, interrupts off, the hart the timer was homed on)
        thread::timer_call_done();
    }
    r
}

/// `dispatch_view_in`'s first two routes, the object calls and the ledger's (a frame of its own: KT13): `None` for a call that is neither.
#[inline(never)]
fn obj_or_ledger(
    objs: &mut ipc::Kobjs<'_>,
    caller: &Caller<'_>,
    n: usize,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Option<Reply> {
    if let Some(r) = obj_section(objs, caller, n, a) {
        return Some(r);
    }
    // (ODV2: the interrupt calls, over the view)
    if matches!(n, nr::INTERRUPT_ACK | nr::INTERRUPT_DELIVER_HERE) {
        return Some(interrupt_call_view(objs, caller, n, a));
    }
    let call = ksys::ledger_call_of(n, staged)?;
    Some(ledger_section(objs, caller, call, (n, a), lent))
}

/// `dispatch_view_in`, after the device-domain calls (ODV3: they take the caller's table inside, around the sections that change it, not for the whole call: a fence
/// wait and a charge are made with none held) (a frame of its own: KT13).
#[inline(never)]
fn dispatch_view_routed(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Reply {
    if let Some(r) = super::proccalls::route(cx, n, a) {
        return r;
    }
    if let Some(r) = device_call(cx, n, a) {
        return r;
    }
    if n == nr::CLOCK_SET {
        return clock_set_call(cx, a);
    }
    dispatch_view_in(cx, n, a, staged, out)
}

/// The device-domain calls (IOMMU-SPEC 4, 7.4, 8.3), over the call's context with no `OBJ0` (ODV3); `None` for any other call (a frame of its own: KT13).
#[inline(never)]
fn device_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Option<Reply> {
    if matches!(n, nr::INTERRUPT_CREATE | nr::RESOURCE_DTB) {
        // (the caller's table is taken inside, for the insert alone)
        let (mut objs, caller) = cx.split();
        return Some(if n == nr::INTERRUPT_CREATE {
            interrupt_create_view(&mut objs, &caller, a)
        } else {
            resource_dtb_view(&mut objs, &caller, a)
        });
    }
    if !matches!(
        n,
        nr::IODOMAIN_CREATE
            | nr::IODOMAIN_MAP
            | nr::IODOMAIN_UNMAP
            | nr::IODOMAIN_DESTROY
            | nr::IODOMAIN_FAULT_READ
            | nr::IODOMAIN_GRANT_VECTOR
            | nr::VMO_CREATE_DMA_IN
            | nr::VMO_CREATE_PHYSICAL
    ) {
        return None;
    }
    crate::iommu::call(super::call::DevCx::new(cx), n, a)
}

/// `dispatch_view`'s calls, over the caller's table (a frame of its own: KT13).
#[inline(never)]
fn dispatch_view_in(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Reply {
    let (mut objs, caller) = cx.split();
    // (`HT` for a call that changes the caller's table: the cell is the caller's own, which lives for the call)
    let _ht = if ksys::reads_handles_only(n)
        || matches!(
            n,
            nr::OBJECT_GET_INFO
                | nr::OBJECT_SET_NAME
                | nr::DEBUG_STAT
                | nr::DEBUG_WRITE
                | nr::INTERRUPT_ACK
                | nr::INTERRUPT_DELIVER_HERE
                | nr::SYSTEM_SET_PLACEMENT
        ) {
        super::htlocks::TableLocks::none()
    } else {
        super::htlocks::TableLocks::of_cell(caller.handles)
    };
    if let Some(r) = obj_or_ledger(&mut objs, &caller, n, a, staged, &mut *out.1) {
        return r;
    }
    view_other(&mut objs, &caller, n, a, out)
}

/// `dispatch_view_in`'s calls over the view that are neither the handles' alone nor the ledger's (a frame of its own: KT13).
#[inline(never)]
fn view_other(
    objs: &mut ipc::Kobjs<'_>,
    caller: &Caller<'_>,
    n: usize,
    a: [u64; 6],
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Reply {
    match n {
        nr::TIMER_SET => timer_set_call(objs, caller, a),
        nr::SYSTEM_SET_PLACEMENT => set_placement_call(objs, caller, a),
        nr::OBJECT_GET_INFO | nr::OBJECT_SET_NAME => info_call(objs, caller, n, a),
        nr::DEBUG_STAT => debug_stat_view(objs, caller, a),
        nr::DEBUG_WRITE => debug_write_view(objs, caller, a),
        _ => ksys_section(objs, caller, n, a, out).unwrap_or_else(|| fail(Status::BadSyscall)),
    }
}

/// `finish_read_free`'s commit (a frame of its own: KT13).
#[inline(never)]
fn commit_free(
    cx: &mut super::call::CallCx,
    d: ksys::Deferred,
    lent: &mut Option<kcore::ipc::CallTag>,
) -> ksys::Committed {
    let (mut objs, caller) = cx.split();
    if caller.aspace.killed().is_some() {
        ksys::deferred_abort(&mut objs, d);
        ksys::Committed::Done(fail(Status::BadState))
    } else {
        let _ht = super::htlocks::TableLocks::of_cell(caller.handles);
        let mut space = ksys::Spaces::of_cell(caller.aspace);
        let mut mem = crate::vmofam::Session::call();
        ksys::deferred_commit(
            &mut objs,
            caller.handles.held_mut(),
            &mut space,
            &mut mem,
            d,
            lent,
        )
    }
}

/// The end of a big read: the copy, then the commit with the caller's table and address space and the memory locks (the order of
/// `dispatch_view`); a process that was killed while its thread copied takes nothing: the message goes back for another reader of the endpoint.
#[inline(never)]
pub(super) fn finish_read_free(
    cx: &mut super::call::CallCx,
    d: ksys::Deferred,
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Option<Reply> {
    // (the copy takes preemption points)
    cx.wake_before_waiting();
    if let Err(e) = copy_deferred(&d) {
        ksys::deferred_abort(&mut cx.objs(), d);
        return Some(Err((e, None, None)));
    }
    let committed = commit_free(cx, d, lent);
    let ksys::Committed::Done(r) = committed;
    Some(r)
}

/// The status of a refusal in `r` (`None` for a success).
pub(super) fn status_of(r: &Reply) -> Option<Status> {
    r.as_ref().err().map(|e| e.0)
}

/// What a call over the caller's objects needs of the caller (ORG4): its handle table, the job its new objects are charged to and its address space. The legacy
/// path takes them from the process record; a converted call from the process's header, with no lock (`call::CallCx`).
pub(super) struct Caller<'a> {
    pub handles: &'a klock::htcell::HtCell,
    pub job: JobId,
    pub aspace: &'a alloc::sync::Arc<klock::aslock::AsCell>,
}

/// The negative-control switches of this kernel (`fault-*` features).
fn ksys_faults() -> ksys::Faults {
    ksys::Faults {
        skip_forced_touch: cfg!(feature = "fault-skip-forced-touch"),
    }
}

/// The calls over the caller's handles alone (T304): no memory lock, no entry of the ledger's gate, no address space. `None` for any other call.
#[inline(never)]
fn obj_section(objs: &mut ipc::Kobjs, p: &Caller<'_>, n: usize, a: [u64; 6]) -> Option<Reply> {
    if n == nr::CHANNEL_READ {
        // (CALL3: the request this read takes records its reader, for a resume to lend to it again)
        objs.answer().set_reader(thread::current() as u64);
    }
    ksys::obj_call(
        n,
        a,
        &mut ksys::ObjCtx {
            objs: objs.reborrow(),
            handles: ksys::Handles::new(p.handles),
            job: p.job,
            faults: ksys_faults(),
            timer: crate::thread::timer_env(n),
        },
    )
}

/// The ledger's calls (T304): inside the ledger's gate alone, after the objects' locks (the order: `OBJ` before the ledger's gate), with no address space and neither
/// `VMO` nor `FRAME`.
#[inline(never)]
fn ledger_section(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    call: ksys::LedgerCall,
    (n, a): (usize, [u64; 6]),
    lent: &mut Option<kcore::ipc::CallTag>,
) -> Reply {
    // (the ledger lazily, OSP4 part 2: the call resolves its handles first, and OBJ comes before the ledger's gate)
    let mut jobs = kmem::lazy_jobs();
    let mut ctx = ksys::JobCtx {
        o: ksys::ObjCtx {
            objs: objs.reborrow(),
            handles: ksys::Handles::new(p.handles),
            job: p.job,
            faults: ksys_faults(),
            timer: crate::thread::timer_env(n),
        },
        jobs: &mut jobs,
        lent: None,
    };
    let r = ksys::ledger_call(call, a, &mut ctx);
    // (a staged `channel_reply`: the call it answered, for the end of its lend)
    if ctx.lent.is_some() {
        *lent = ctx.lent.take();
    }
    r
}

/// The calls of the `ksys` crate (IPC, VMOs, jobs) that copy user memory or touch the VMO store, over the caller's address space and the memory
/// locks; `None` for a call none of them knows. (the memory locks are held only inside this section: every other call may take the big kernel
/// lock, which comes before them in the order)
#[inline(never)]
fn ksys_section(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    n: usize,
    a: [u64; 6],
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Option<Reply> {
    // (the caller's address space, taken at each reach of its memory and let go after it: after the objects' locks, before the memory locks, OSP4 part 2)
    let mut space = ksys::Spaces::of_cell(p.aspace);
    ksys_section_in(objs, p, &mut space, (n, a), out)
}

/// `ksys_section`'s context, over the caller's space (a frame of its own: the space's record is the caller's).
#[inline(never)]
fn ksys_section_in(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    space: &mut ksys::Spaces,
    (n, a): (usize, [u64; 6]),
    out: (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Option<Reply> {
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::Ctx {
        objs: objs.reborrow(),
        handles: ksys::Handles::new(p.handles),
        job: p.job,
        aspace: space,
        mem: &mut mem,
        faults: ksys_faults(),
        timer: crate::thread::timer_env(n),
        job_sched: crate::thread::job_sched(),
        windows: crate::kmem::device_windows(),
        defer_out: true,
        deferred: None,
        lent: None,
    };
    ksys_calls(n, a, &mut ctx, out)
}

/// `ksys_section`'s calls, on the context it built (a frame of its own: KT13).
#[inline(never)]
fn ksys_calls(
    n: usize,
    a: [u64; 6],
    ctx: &mut ksys::Ctx<'_, kmem::DirectMap>,
    (deferred, lent): (
        &mut Option<ksys::Deferred>,
        &mut Option<kcore::ipc::CallTag>,
    ),
) -> Option<Reply> {
    let r = ksys::ipc_call(n, a, ctx);
    if r.is_some() {
        core::mem::swap(deferred, &mut ctx.deferred);
        *lent = ctx.lent.take();
        return r;
    }
    let r = ksys::vmo_call(n, a, ctx);
    if r.is_some() {
        return r;
    }
    ksys::job_call(n, a, ctx)
}

/// `object_get_info` (the topics that read no process: HANDLE_BASIC, VMO, JOB, TIMER, NAME of anything but a process) and `object_set_name` with no `OBJ0` (ORG4): over the
/// caller's table, its space for the buffer, the VMO store and the ledger, and a machine that reads and writes a thread's name in its record. A frame of its own (KT13).
#[inline(never)]
fn info_call(objs: &mut ipc::Kobjs, p: &Caller<'_>, n: usize, a: [u64; 6]) -> Reply {
    let mut space = ksys::Spaces::of_cell(p.aspace);
    info_call_in(objs, p, &mut space, (n, a))
}

/// `info_call` over the caller's space (a frame of its own: KT13).
#[inline(never)]
fn info_call_in(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    space: &mut ksys::Spaces,
    (n, a): (usize, [u64; 6]),
) -> Reply {
    if n == nr::OBJECT_GET_INFO && a[1] == abi::info::JOB {
        thread::charge_running(); // (the CPU time of what runs now, the caller included, is brought up to date before it is read: AB6)
    }
    let mut mem = crate::vmofam::Session::call();
    let mut machine = super::calls::KernelMachine::direct();
    let handles = ksys::Handles::new(p.handles);
    let r = if n == nr::OBJECT_SET_NAME {
        ksys::object_set_name_in(
            &a,
            &mut ksys::NameCtx {
                objs: objs.reborrow(),
                handles: &handles,
                procs: None,
                mem: &mut mem,
                machine: &mut machine,
            },
            space,
        )
    } else {
        // (the CPU times of the THREAD and PROCESS topics are the section's: those two topics never come here)
        ksys::object_get_info_in(
            &a,
            &mut ksys::InfoCtx {
                objs: objs.reborrow(),
                handles: &handles,
                procs: None,
                mem: &mut mem,
                machine: &machine,
            },
            space,
        )
    };
    r.map_err(|e| (e, None, None))
}

/// `timer_set(timer, ptr, size)` (OF1, OF2) in two sections: the record is read over the caller's memory and the memory locks (`ksys::timer_set_read`), which are let go; then
/// the timer is armed under its own locks (`ksys::timer_set_apply`): a timer on a CPU clock reads the scheduler's accounts and sets an alarm in it, which takes
/// run-queue locks, and those come before the memory locks in the order (SCHED-SMP-SPEC 3.3).
#[inline(never)]
fn timer_set_call(objs: &mut ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    let rec = timer_set_record(objs, p, &a).map_err(|e| (e, None, None))?;
    ksys::timer_set_apply(
        objs,
        p.handles,
        Handle(a[0]),
        &thread::timer_env(nr::TIMER_SET),
        rec,
    )
    .map(ksys::timer_set_results)
    .map_err(|e| (e, None, None))
}

/// `timer_set`'s first section: the memory locks are held in here only.
#[inline(never)]
fn timer_set_record(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    a: &[u64; 6],
) -> Result<ksys::TimerRecord, Status> {
    // (the caller's space taken at each copy, after the objects: OSP4 part 2)
    let mut space = ksys::Spaces::of_cell(p.aspace);
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::Ctx {
        objs: objs.reborrow(),
        handles: ksys::Handles::new(p.handles),
        job: p.job,
        aspace: &mut space,
        mem: &mut mem,
        faults: ksys_faults(),
        timer: thread::timer_env(nr::TIMER_SET),
        job_sched: thread::job_sched(),
        windows: crate::kmem::device_windows(),
        defer_out: false,
        deferred: None,
        lent: None,
    };
    ksys::timer_set_read(a, &mut ctx)
}

/// `clock_set(clock, ptr, size)` (CLK1): the record read over the caller's memory and the memory locks, let go; the new setting published under the
/// clock's `OBJ`; then the timers armed on the clock turned, a slice at a time ([`kcore::ipc::clock_walk_step`]), with the wakes made and a preemption
/// point between two slices and no lock held across it. The walk goes to its end whatever happens to the caller (a kill takes effect at the return).
/// A hart whose timers were turned is poked, so that it arms its hardware timer for the new keys.
#[inline(never)]
fn clock_set_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let mut walk = clock_set_publish(cx, &a)?;
    clock_set_walk(cx, &mut walk);
    Ok((None, None))
}

/// The record read and the new setting published. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::type_complexity)] // INVARIANT: the error is a `Reply`'s
fn clock_set_publish(
    cx: &mut super::call::CallCx,
    a: &[u64; 6],
) -> Result<ipc::ClockWalk, (Status, Option<u64>, Option<u64>)> {
    let (mut objs, caller) = cx.split();
    let (offset, ppb, step) =
        clock_set_record(&mut objs, &caller, a).map_err(|e| (e, None, None))?;
    ipc::clock_publish_in(&mut objs, caller.handles, Handle(a[0]), offset, ppb, step)
        .map_err(|e| (e, None, None))
}

/// `clock_set`'s walk, to its end. A frame of its own (KT13).
#[inline(never)]
fn clock_set_walk(cx: &mut super::call::CallCx, walk: &mut ipc::ClockWalk) {
    loop {
        let step = {
            let (mut objs, _) = cx.split();
            let now = thread::now_ns();
            ipc::clock_walk_step(&mut objs.view(), walk, now)
        };
        if let Some(hart) = step.turned {
            thread::timers_changed_on(hart);
        }
        if step.done {
            return;
        }
        cx.window();
    }
}

/// `clock_set`'s first section: the memory locks are held in here only.
#[inline(never)]
fn clock_set_record(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    a: &[u64; 6],
) -> Result<(i64, i64, bool), Status> {
    let mut space = ksys::Spaces::of_cell(p.aspace);
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::Ctx {
        objs: objs.reborrow(),
        handles: ksys::Handles::new(p.handles),
        job: p.job,
        aspace: &mut space,
        mem: &mut mem,
        faults: ksys_faults(),
        timer: kcore::timer::Env::default(),
        job_sched: thread::job_sched(),
        windows: crate::kmem::device_windows(),
        defer_out: false,
        deferred: None,
        lent: None,
    };
    ksys::clock_set_read(a, &mut ctx)
}

/// `system_set_placement(resource, policy)`.
#[inline(never)]
fn set_placement_call(objs: &mut ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    ipc::resource_of(objs, p.handles, Handle(a[0])).map_err(|e| (e, None, None))?;
    if thread::set_placement(a[1]) {
        Ok((None, None))
    } else {
        fail(Status::InvalidArgs)
    }
}

/// The retained device tree's VMO and length, written once at boot (`retain_dtb`) and read with no lock (ODV3): the length is the flag (the tree is never empty), stored last.
static DTB_VMO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DTB_UID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static DTB_LEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The retained tree's VMO and length, once `retain_dtb` has made it.
fn dtb_words() -> Option<(kcore::aspace::VmoRef, u64)> {
    let len = DTB_LEN.load(Ordering::Acquire);
    (len != 0).then(|| {
        let vmo = kcore::aspace::VmoRef {
            id: DTB_VMO.load(Ordering::Relaxed),
            uid: DTB_UID.load(Ordering::Relaxed),
        };
        (vmo, len)
    })
}

/// `resource_dtb(resource, job)`: a read-only VMO object over the kernel's one retained copy of the device tree (T342, OD305), charged as an object to the job
/// `a[1]` names (a handle with MANAGE, or 0 for the caller's own, AC4), whose creation policy may forbid VMOs (ACCESS_DENIED, nothing made). It copies nothing
/// and charges no pages: the tree's pages were charged to the root job once, at boot, and the object holds a reference of its own on them. No `OBJ0` (ODV3): the
/// tree is two words read with no lock, the handles are looked up with none, and the caller's table is taken for the insert alone.
#[inline(never)]
fn resource_dtb_view(objs: &mut ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    let handles = ksys::Handles::new(p.handles);
    // (ODV3: over the view, one take of each object's own lock, no `OBJ0`)
    let v = objs.view();
    kcore::ipc_dev::resource_of(&v, &handles, Handle(a[0])).map_err(|e| (e, None, None))?;
    // (the job pinned in the take that resolves it, `ipc_dev::job_held`, and given back once the object is made or refused)
    let mut jobs = kmem::lazy_jobs();
    let job = kcore::ipc_dev::job_held(&v, &handles, p.job, a[1], &mut jobs)
        .map_err(|e| (e, None, None))?;
    let r = resource_dtb_held(objs, p, job);
    (&mut jobs as &mut dyn kcore::job::JobsAt).at(|j| j.release(job));
    r
}

/// `resource_dtb` once the payer's job is held: the tree, the policy, the view object. A frame of its own (KT13).
#[inline(never)]
fn resource_dtb_held(objs: &mut ipc::Kobjs, p: &Caller<'_>, job: kcore::job::JobId) -> Reply {
    let Some((id, len)) = dtb_words() else {
        return fail(Status::NotSupported);
    };
    // (AC4: the job's creation policy, before anything is charged; the VMO's object takes the payer it gives, T329)
    let payer = match kmem::jobs().jobs().admit(job, abi::deny::VMO) {
        Ok(p) => p,
        Err(e) => return fail(ksys::job_status(e)),
    };
    match dtb_object(objs, p, id, payer) {
        Ok(hd) => Ok((Some(hd.0), Some(len))),
        Err(e) => fail(e),
    }
}

/// The view object of `resource_dtb` (`ksys::vmo_view_object`) in a frame of its own (KT13: a section's session is a large local).
#[inline(never)]
fn dtb_object(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    id: kcore::aspace::VmoRef,
    payer: kcore::job::Payer,
) -> Result<Handle, Status> {
    // (the caller's table for the insert alone: a lookup, the family's lock and the object's are taken with `HT` let go)
    let mut mem = crate::vmofam::Session::call();
    ksys::vmo_view_object(
        objs,
        &mut ksys::Handles::new(p.handles),
        &mut mem,
        id,
        payer,
    )
}

/// Make the kernel's one retained copy of the device tree (T342, OD305), at boot after the user state: the tree's bytes with the firmware's seeds zeroed
/// (HD1: they are the kernel's), scrubbed in a heap copy first so that no frame of the VMO ever holds them, in a VMO charged to the root job whole and
/// held by the kernel's own reference for good (a job's death frees nothing of it). Says what it did on the console; no tree, or no memory for the
/// copy, leaves `resource_dtb` answering NOT_SUPPORTED.
pub(crate) fn retain_dtb() -> Result<(), Status> {
    let Some(blob) = crate::dtb::dtb_blob().filter(|b| b.len() <= abi::limits::MAX_DTB_BYTES)
    else {
        return Ok(());
    };
    let copy = scrubbed_dtb(blob).ok_or(Status::NoMemory)?;
    let id = crate::vmofam::vmo_with_bytes(&copy, JobId::ROOT)?;
    DTB_VMO.store(id.id, Ordering::Relaxed);
    DTB_UID.store(id.uid, Ordering::Relaxed);
    DTB_LEN.store(blob.len() as u64, Ordering::Release);
    Ok(())
}

/// A heap copy of the device tree with the firmware's seeds zeroed (HD1). `None`: no memory for it (a call-driven allocation of the tree's size, class
/// R: refused rather than the allocation-error panic, T150).
#[inline(never)]
fn scrubbed_dtb(blob: &[u8]) -> Option<Vec<u8>> {
    let seeds = crate::dtb::chosen_seeds();
    let mut copy = Vec::new();
    crate::heap::transient(|| copy.try_reserve_exact(blob.len())).ok()?;
    copy.extend_from_slice(blob);
    for (off, len) in [seeds.rng_seed, seeds.kaslr_seed].into_iter().flatten() {
        if let Some(range) = copy.get_mut(off..off.saturating_add(len)) {
            range.fill(0);
        }
    }
    Some(copy)
}

/// `interrupt_create(resource, irq, job)`: a wired source's object, its identity on the calling hart's interrupt file. No `OBJ0` (ODV3): the source's word is **claimed**
/// first (`IrqOwners::claim`, one compare-and-swap: of two creators of a source at most one goes on, and the burial of an older, dead owner leaves a claimed source
/// alone), then the identity is taken, the object made (under the caller's table, then its own lock), the word names it, and the source is unmasked. A failure after the
/// claim gives the identity back, if it was taken, and the claim.
#[inline(never)]
fn interrupt_create_view(objs: &mut ipc::Kobjs, p: &Caller<'_>, a: [u64; 6]) -> Reply {
    let Some(owners) = irq_owners() else {
        return fail(Status::InvalidArgs);
    };
    let (irq, payer) = match interrupt_create_check(objs, owners, p, a) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let r = interrupt_create_held(objs, owners, p, irq as u32, payer);
    // (the use of the job `interrupt_create_check` took with the job's resolve, held across the creation, `ipc_dev::job_held`)
    ipc::hot::payer_give(&mut kmem::lazy_jobs(), payer);
    r
}

/// [`interrupt_create_view`] once the checks passed and the payer's job is held: the claim, the identity, the object, the word and the unmask. A frame of its own (KT13).
#[inline(never)]
fn interrupt_create_held(
    objs: &mut ipc::Kobjs,
    owners: &kcore::irqown::IrqOwners,
    p: &Caller<'_>,
    irq: u32,
    payer: kcore::job::Payer,
) -> Reply {
    // (the claim: BAD_STATE for a live owner, or a creator that got there first)
    let claimed = {
        let v = objs.view();
        owners.claim(v.cells(), irq, |o| {
            kcore::ipc_dev::interrupt_owns(&v, o, irq)
        })
    };
    if let Err(e) = claimed {
        return fail(e);
    }
    // an identity on the calling hart's interrupt file first (IOMMU4: the kernel's choice, never source + 1), then the object
    if let Err(e) = crate::aia::take(irq) {
        owners.unclaim(irq);
        return fail(e);
    }
    match interrupt_object(objs, p, irq, payer) {
        Ok((hd, obj)) => {
            // (OSP5 item 4: the source's word names the object before the source is unmasked; the external-interrupt path reads it with no lock)
            owners.set(irq, obj);
            if kcore::ipc_dev::interrupt_owns(&objs.view(), obj, irq) {
                // (the unmask only while the word still names the object, looked at under the source's lock: a sibling's close and burial after the look above,
                // and a newer creator's claim and take after that, leave the source alone; review of the follow-up, finding 3)
                crate::aia::enable_if(irq, || owners.names(irq, obj));
            } else {
                // (a sibling thread closed the new handle before the word named it: that burial saw the claim and left the route; this one ends it, ODV3 review M2)
                super::wake::bury_wired(irq);
            }
            Ok((Some(hd.0), None))
        }
        Err(e) => {
            // (the identity goes back; the source stays masked, as it was; the claim is let go)
            crate::aia::release(irq);
            owners.unclaim(irq);
            fail(e)
        }
    }
}

/// `interrupt_create`'s object, the hot way (`ksys::iodomain::make_object`: the caller's table for the insert alone, never under `AIA`; the room path on `Full`); the
/// caller holds a use of the payer's job across it. A frame of its own (KT13).
#[inline(never)]
fn interrupt_object(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    irq: u32,
    payer: kcore::job::Payer,
) -> Result<(Handle, kcore::object::ObjId), Status> {
    let mut handles = ksys::Handles::new(p.handles);
    let mut jobs = kmem::lazy_jobs();
    let (made, _) = ksys::iodomain::make_object(
        objs,
        &mut handles,
        &mut jobs,
        |v, t, room, jobs| ipc::hot::interrupt_create(v, t, room, irq, payer, jobs),
        |objs, t, q| ipc::interrupt_object_create_in(objs, t, irq, q),
        payer,
    );
    made
}

/// `interrupt_create`'s checks, and the job that pays (AC4: `a[2]`, a job handle with MANAGE or 0 for the caller's own): the resource, the job handle, the source (only the sources the tree's admitted devices name on the APLIC: 0, a number past 32 bits
/// and any other source are refused) and its slot (T183: the table is sized by the highest allowed source, so an allowed source has a slot; a missing one
/// is refused, not ignored), free (a first look; the claim decides).
#[inline(never)]
fn interrupt_create_check(
    objs: &mut ipc::Kobjs,
    irq_owners: &kcore::irqown::IrqOwners,
    p: &Caller<'_>,
    a: [u64; 6],
) -> Result<(u64, kcore::job::Payer), Status> {
    let handles = ksys::Handles::new(p.handles);
    // (ODV3: over the view, one take of each object's own lock, no `OBJ0`)
    let v = objs.view();
    kcore::ipc_dev::resource_of(&v, &handles, Handle(a[0]))?;
    // (the job pinned in the take that resolves it, `ipc_dev::job_held`: the call's use, given back at its end, or here on a refusal)
    let mut jobs = kmem::lazy_jobs();
    let job = kcore::ipc_dev::job_held(&v, &handles, p.job, a[2], &mut jobs)?;
    let r = interrupt_create_admit(irq_owners, a[1], job);
    if r.is_err() {
        (&mut jobs as &mut dyn kcore::job::JobsAt).at(|j| j.release(job));
    }
    r
}

/// `interrupt_create_check` once the job is held: the source and its slot, then the policy. A frame of its own (KT13).
#[inline(never)]
fn interrupt_create_admit(
    irq_owners: &kcore::irqown::IrqOwners,
    irq: u64,
    job: kcore::job::JobId,
) -> Result<(u64, kcore::job::Payer), Status> {
    if irq == 0 || irq > u64::from(u32::MAX) || !crate::aia::irq_allowed(irq as u32) {
        return Err(Status::InvalidArgs);
    }
    if !irq_owners.has(irq as u32) {
        return Err(Status::InvalidArgs);
    }
    // (AC4: the job's creation policy, at the charge: ACCESS_DENIED before the identity is taken or anything is made; the object takes the payer, T329)
    let payer = kmem::jobs()
        .jobs()
        .admit(job, abi::deny::INTERRUPT)
        .map_err(ksys::job_status)?;
    Ok((irq, payer))
}

/// `interrupt_ack` and `interrupt_deliver_here` over the call's view (ODV2: no `OBJ0`), each in a frame of its own (KT13): what they answer is a status or the claims,
/// made into the call's reply here.
#[inline(never)]
fn interrupt_call_view(objs: &mut ipc::Kobjs, p: &Caller<'_>, n: usize, a: [u64; 6]) -> Reply {
    let h = Handle(a[0]);
    if n == nr::INTERRUPT_ACK {
        interrupt_ack_view(objs, p, h).map(|c| (Some(c), None))
    } else {
        interrupt_deliver_here_view(objs, p, h).map(|()| (None, None))
    }
    .map_err(|e| (e, None, None))
}

/// `interrupt_deliver_here(interrupt)`: a wired source's identity moves to this hart's file (`AIA` and the source's lock, synchronous: IOMMU-SPEC 8.5, exception 4), a
/// vector's is `iommu::deliver_here_vector` (the same, `AIA`, `IOMMU` and the fence).
#[inline(never)]
fn interrupt_deliver_here_view(
    objs: &mut ipc::Kobjs,
    p: &Caller<'_>,
    h: Handle,
) -> Result<(), Status> {
    let handles = ksys::Handles::new(p.handles);
    let (_, vector) = ipc::interrupt_kind_of(objs, &handles, h, Rights::MANAGE)?;
    if let Some(v) = vector {
        return crate::iommu::deliver_here_vector(v);
    }
    let (_, irq) = ipc::interrupt_of(objs, &handles, h, Rights::MANAGE)?;
    crate::aia::move_here(irq)
}

/// `interrupt_ack(interrupt)`: a vector's is one take of the object's lock and a placement request (`iommu::interrupt_ack_vector`); a wired source's is the object's take,
/// then the source's own lock for the aim and the unmask (`aia::reenable`), and a request that the source follow this hart. Its claims.
#[inline(never)]
fn interrupt_ack_view(objs: &mut ipc::Kobjs, p: &Caller<'_>, h: Handle) -> Result<u64, Status> {
    let handles = ksys::Handles::new(p.handles);
    let (obj, vector) = ipc::interrupt_kind_of(objs, &handles, h, Rights::MANAGE)?;
    if let Some(v) = vector {
        return crate::iommu::interrupt_ack_vector(objs, obj, v);
    }
    let (irq, claims) = ipc::interrupt_ack(objs, obj)?;
    crate::aia::reenable(irq);
    Ok(claims)
}

/// `##BENCH <name> <decimal value> <unit>`: names and units are single words of letters, digits, `_` and `/`.
pub(super) fn is_bench_line(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("##BENCH ") else {
        return false;
    };
    let mut w = rest.split(' ');
    let word = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
    };
    match (w.next(), w.next(), w.next(), w.next()) {
        (Some(n), Some(v), Some(u), None) => {
            word(n) && !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) && word(u)
        }
        _ => false,
    }
}

/// Write user output to the console as whole lines. Each `debug_write` call is flushed at
/// its end (a call that does not finish with a newline gets one), and a line longer than
/// 512 bytes is cut, so a program can never leave a half line behind to swallow its next
/// message. A well-formed `##TEST name PASS|FAIL ...` line is a result and is counted;
/// any other line starting `##` is prefixed so user code cannot forge the kernel's
/// verdict lines (`##DONE`, `##PANIC`, `##BOOT`).
/// The lines a `debug_write` of `bytes` shows: cut at each newline and at 512 characters, printable ASCII only (anything else is a dot), and what is
/// left when the bytes end is a line too. `line` carries a partial line from one call to the next (it is empty at the end of every call).
#[inline(never)]
fn debug_lines(line: &mut String, bytes: &[u8]) -> alloc::vec::Vec<String> {
    let mut out = alloc::vec::Vec::new();
    for &b in bytes {
        if b == b'\n' {
            out.push(core::mem::take(line));
        } else {
            // Printable ASCII only: control bytes and anything else become '.'.
            line.push(if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            });
            if line.len() >= 512 {
                out.push(core::mem::take(line));
            }
        }
    }
    if !line.is_empty() {
        out.push(core::mem::take(line));
    }
    out
}

/// Show one line, as the console shows a program's output: a well-formed `##BENCH` or `##PAUSE` line and a well-formed `##TEST name PASS|FAIL` result pass through
/// (the verdicts are counted in `pass` and `fail`), any other line starting `##` is prefixed so user code cannot forge the kernel's verdict lines.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a pair of test counters
#[inline(never)]
fn show_debug_line(text: &str, pass: &mut u32, fail: &mut u32) {
    // A well-formed `##BENCH name value unit` line (SCHED-SMP-SPEC 6.1, amends OD28) passes through like a result.
    if is_bench_line(text) || kcore::testlog::is_pause_line(text) {
        let _ = writeln!(Console, "{text}");
        return;
    }
    let verdict = text.strip_prefix("##TEST ").and_then(|rest| {
        let mut words = rest.split_whitespace();
        words.next()?;
        match words.next()? {
            "PASS" => Some(true),
            "FAIL" => Some(false),
            _ => None,
        }
    });
    match verdict {
        Some(true) => {
            *pass = pass.saturating_add(1);
            let _ = writeln!(Console, "{text}");
        }
        Some(false) => {
            *fail = fail.saturating_add(1);
            let _ = writeln!(Console, "{text}");
        }
        None if text.starts_with("##") => {
            // One piece, so the console's line guard sees a line that starts with "user:".
            let _ = Console.write_str(&alloc::format!("user: {text}\n"));
        }
        None => {
            let _ = writeln!(Console, "{text}");
        }
    }
}

/// The bytes of a `debug_write`, copied under the address-space lock and the memory locks (no big lock). The pager need is the calling thread's (one slot each, `vmofam::put_need`), so the copy leaves it as it found it; a failed copy hands the need it may have met (boxed: it is large) to its caller, which puts it back under the
/// call's end for `need_restart`. A frame of its own for the stack budget.
#[inline(never)]
fn copy_debug_bytes(
    aspace: &alloc::sync::Arc<klock::aslock::AsCell>,
    ptr: u64,
    len: usize,
) -> Result<Vec<u8>, (Status, Option<alloc::boxed::Box<kcore::aspace::PagerNeed>>)> {
    let _as = klock::aslock::AsCell::hold(aspace);
    // (a local session, no big lock: the need it may meet goes to the caller, which puts it in the slot under the big lock)
    let mut mem = crate::vmofam::Session::local();
    let r = copy_from_user_in(aspace.held_mut(), &mut mem, ptr, len);
    let need = mem.take_need();
    r.map_err(|e| (e, need.map(alloc::boxed::Box::new)))
}

/// Add the well-formed `##TEST name PASS|FAIL` lines among `lines` to the tally (atomics).
#[inline(never)]
fn tally_verdicts(lines: &[String]) {
    let (mut pass, mut fail) = (0u32, 0u32);
    for text in lines {
        let mut words = match text.strip_prefix("##TEST ") {
            Some(rest) => rest.split_whitespace(),
            None => continue,
        };
        if words.next().is_some() {
            match words.next() {
                Some("PASS") => pass = pass.saturating_add(1),
                Some("FAIL") => fail = fail.saturating_add(1),
                _ => {}
            }
        }
    }
    if pass > 0 {
        super::REPORTED_PASS.fetch_add(pass, Ordering::Relaxed);
    }
    if fail > 0 {
        super::REPORTED_FAIL.fetch_add(fail, Ordering::Relaxed);
    }
}

/// Show the lines of a `debug_write` (no big lock: the console's own lock keeps each line whole).
#[inline(never)]
fn show_debug_lines(lines: &[String]) {
    let (mut pass, mut fail) = (0u32, 0u32);
    for text in lines {
        show_debug_line(text, &mut pass, &mut fail);
    }
}

/// The lines of a `debug_write`, counted and shown (no big lock).
#[inline(never)]
fn show_debug_write(bytes: &[u8]) {
    let mut partial = String::new();
    let lines = debug_lines(&mut partial, bytes);
    // (the verdicts are counted before they are shown: the kernel's own `##DONE` line reads the tally)
    tally_verdicts(&lines);
    show_debug_lines(&lines);
}

/// `decode_user` says Syscall only for a trap `is_syscall` already took.
#[cold]
fn unreachable_syscall() {}
