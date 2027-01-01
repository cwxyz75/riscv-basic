//! The hot calls with **no `OBJ0`** (OSP4 part 3; SCHED-SMP-SPEC amendment of 2026-12-04 (b)): `channel_write`, `channel_read`, `channel_read_txid`,
//! `channel_call`, `socket_write`, `socket_read`, `socket_shutdown`, `object_signal`, `port_queue`, `port_wait` (`port_wait_many`) and `object_wait`,
//! and since OSP5 item 5 object creation and the last close: `channel_create`, `event_create`, `port_create`, `timer_create`, `vmo_create` (the
//! object; its store is made before, in its own section under the memory locks) and `handle_close` (`create_hot`, `close_hot`), reached from the trap handler's quiet path (`arch::trap::lock_free_syscall`) as `futex_wait` is. Each runs `kcore::ipc::hot` over a view of the
//! registry's shared part (`View`: the slot cells, each slot under its own lock) with an answer of this call's own, and the caller's handle table
//! under its `HT`, taken **before** any object lock (HT < OBJ) and never under one.
//!
//! **The caller's context with no `UserState`.** What the full path finds in the process table, the hart publishes at every return to user mode:
//! `cur_pid`, `cur_as` (the address space) and `cur_ht` (the handle table's cell), written by `publish_running` and by `activate_current_quiet` from the
//! thread's own binding. A call reads them **at entry**, before anything in it can switch threads, and keeps them in [`Ctx`] for its whole length (a
//! window of a long copy may switch the thread to another hart, whose published values are another thread's). They are valid for the call because the
//! process outlives its running thread: a process is torn down only by its last thread on its way out (`teardown_take`), and this thread is in a call.
//! The thread's observer record is in its own record (`thread::obs_rec`: a user thread is made with one, WN2; cleared where it retires).
//!
//! **Fallbacks** (the call returns `false` with **nothing changed** and the trap takes the full path, which makes the call from the start): a return that
//! is not quiet at entry (the attention word moved, a suspend or interrupt pending anywhere, a copy-on-write sync owed); a
//! 32-bit argument too wide; a size over its limit; a staging
//! failure (a bad pointer, a page a pager owes, no memory: the full path reports the error in the order SYSCALLS.md gives); a copy out that failed, or
//! a read whose process was marked or whose thread was interrupted during its copy (the hot read put everything back); `HotError::Full` (an allocation under a lock, a credit owed, a port to prune,
//! a creation the table, the job's quota or policy, the registry's room or its lists' room refuses, or one past the collector's trigger: the full path
//! reports the refusal or starts the collector); a creation under memory pressure; a LARGE or physical `vmo_create`, or one whose arguments the full path
//! refuses; a wait that ended for an interrupt or
//! a move of the attention word (the registration is forgotten first). Each is cold. A `channel_call` whose request was queued cannot be made again:
//! its fallbacks after the send (an interrupt, a kill, a stop, a reply whose copy failed, a re-registration with no room) end on the full path's reply
//! half (`waits::call_reply`, on the full path), which reports as the full call always has.
//!
//! **Creation and the last close (OSP5 item 5).** A create resolves its payer (the caller's job, or the one a `JOB` handle names) under `HT` and
//! keeps a use of the job until the call ends (`payer_take`, `payer_give`: a job's ledger slot is reused once its record is freed), makes its slots
//! and queues before `HT` (`CreateRoom`, given back if unused), and then under `HT` and one pin admits, charges the job under
//! the ledger (no lock), places and inserts (SW1). A close removes the handle under `HT` and, when it was the last reference of an object `release_hot` finds
//! simple (`hot_ok`: a kind the hot path destroys, no handles queued in it, no close watch, not tracked, not a CPU-clock timer), destroys it in the same
//! pin, its observers drained and its bindings told in place (`View::destroyed`); the credit back to
//! the job (the ledger, no lock), a VMO's store and the body's drop come after every lock. A close the hot path finds not simple pushes the release into the
//! answer, which ends on the full path's bounded release (`finish_full`): the handle is already gone, so the close is never made twice.
//!
//! **Staging (K6).** A write's bytes and handle words are copied in before any lock. A read holds its message (`hot::HeldRead`: its bytes moved out
//! under the end's lock, every other read skips it), copies the bytes with **no lock held** (in `COPY_CHUNK` pieces with a window between), and only
//! then takes the caller's `HT` to move the message's handles into the table and write their numbers (at most `MAX_MSG_HANDLES` words, the one copy
//! made under `HT`, which must be able to take them back); a failed copy or a full table puts the message back, first. A `port_wait` copies its
//! records with no lock held (its poll looks the handle up with no `HT`), and its poll puts them back on a failed copy. No user copy and no allocation
//! under an object lock.
//!
//! **Epoch sections (OD319 item 8 (a), SW1).** Each operation runs in one `kdomain::pin()`, from the handle's lookup through the slot's generation
//! check to the use; no copy and no sleep is in a pin (a commit or a put-back after a copy is in a new one). A handle in flight (a write: out of the
//! table, into the message; a read: out of the message, into the table) is moved inside one pin, which a sweep's start waits out before it reads the
//! roots (`kdomain::grace_*`, `ksys::UserState::sweep_slice`): a read's handles stay in its held message, where the sweep traces them, until that
//! pin, after the copy of the bytes.

use super::*;
use kcore::hview::Lookup;
use kcore::ipc::hot;
use kcore::ipc::{CallTag, HotError};
use kcore::observe::{Answer, ObsKind, View};

/// The timers the hot views carry: a set over the kernel's timer queues (OSP5: `timer_create` enters a new timer in its hart's queue, and the last
/// `handle_close` of one takes it out, `TimerSet::queues`; the CPU list stays the registry's, and a timer on a CPU clock is closed on the full path).
/// An empty set from `init` until the queues exist (`set_timer_queues`, at boot); each kept for good.
static HOT_TIMERS: core::sync::atomic::AtomicPtr<kcore::timer::TimerSet> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Make the hot calls' timer set (boot, once, with the user state): with no queues yet (a hot `timer_create` goes to the full path until they exist).
pub(super) fn init() {
    let t = alloc::boxed::Box::leak(alloc::boxed::Box::new(kcore::timer::TimerSet::new()));
    HOT_TIMERS.store(t, Ordering::Release);
}

/// The hot calls' timer set over the kernel's queues (boot, once, from `timers::init`, before any timer is made): the share of the queues the
/// registry's set holds too.
pub(super) fn set_timer_queues(
    qs: alloc::sync::Arc<kcore::timer::Queues>,
    cpu: alloc::sync::Arc<kcore::timer::CpuTimers>,
) {
    let mut set = kcore::timer::TimerSet::new();
    if set.set_queues(qs).is_ok() {
        // (the CPU list and the scheduler's clocks: the timer interrupt's CPU expiry runs over this set, with no `OBJ0`, K19)
        set.set_cpu_timers(cpu);
        set.set_cpu_source(crate::thread::cpu_source());
        let t = alloc::boxed::Box::leak(alloc::boxed::Box::new(set));
        HOT_TIMERS.store(t, Ordering::Release);
    }
}

pub(super) fn hot_timers() -> Option<&'static kcore::timer::TimerSet> {
    let p = HOT_TIMERS.load(Ordering::Acquire);
    // SAFETY: null, or the leaked box `init` stored (never freed, never written after it is published).
    unsafe { p.as_ref() }
}

/// The calls this module takes.
pub fn is_hot(n: usize) -> bool {
    matches!(
        n,
        nr::CHANNEL_WRITE
            | nr::CHANNEL_READ
            | nr::CHANNEL_REPLY
            | nr::CHANNEL_CALL
            | nr::CHANNEL_REPLY_WAIT
            | nr::SOCKET_WRITE
            | nr::SOCKET_WRITEV
            | nr::SOCKET_READ
            | nr::SOCKET_READV
            | nr::SOCKET_SHUTDOWN
            | nr::OBJECT_SIGNAL
            | nr::OBJECT_SIGNAL_PEER
            | nr::PORT_QUEUE
            | nr::PORT_WAIT_MANY
            | nr::OBJECT_WAIT
            | nr::OBJECT_WAIT_BYTES
            // (TTB3: the thread calls, which take no object lock: the target's own part, and the thread object's own lock)
            | nr::THREAD_SUSPEND
            | nr::THREAD_RESUME
            | nr::THREAD_INTERRUPT
            // (OSP7: a timer's arming on the monotonic clock)
            | nr::TIMER_SET
            // (OSP5: creation and the last close with no `OBJ0`)
            | nr::CHANNEL_CREATE
            | nr::EVENT_CREATE
            | nr::PORT_CREATE
            | nr::TIMER_CREATE
            | nr::VMO_CREATE
            | nr::HANDLE_CLOSE
    )
}

/// What a hot call knows of its caller, read at entry (see the module comment).
struct Ctx {
    aspace: &'static klock::aslock::AsCell,
    ht: &'static klock::htcell::HtCell,
    shared: &'static kcore::object::Shared<ipc::KObj>,
    timers: &'static kcore::timer::TimerSet,
    /// The attention word's value at entry (the return's comparison, KSC2).
    seen: u64,
    /// The thread may have left this hart (a sleep, or a window of a long copy): the return publishes again (`activate_current_quiet`).
    moved: bool,
    /// The hart's published process at entry (`cur_pid`): a switch clears it (`thread::reschedule`, `kcore::attention::leave`), so the return finds
    /// another value exactly when the thread was switched somewhere in the call that did not set `moved` (a window of the full path's release that a
    /// last close hands over, `finish_full`; the cleanup after it), and publishes again.
    pid: u64,
    /// The third result register (CALL2): a `channel_read`'s reply id of the request it read, 0 for a plain message; written to the frame's `a3` by that call alone.
    a3: Option<u64>,
    /// The hart's page-table register at entry: a call that installs another table with no switch (a last close handed to the full path that tears down a
    /// never-started child process, whose `lifecycle::teardown` loads the kernel's table first) leaves a different value, and the return installs the
    /// thread's own space again (`activate_current_quiet`).
    table: u64,
}

impl Ctx {
    /// Has the process been marked (killed, stopped, a thread suspended) since the call began, or a thread interrupted?
    fn disturbed(&self) -> bool {
        self.aspace.attention().load() != self.seen || thread::interrupt_pending_own()
    }
}

/// The caller's context, if the call may run here: `None` when the return is not quiet or the hart has no process (the full path).
fn enter() -> Option<Ctx> {
    let me = crate::percpu::this();
    let (cell, ht) = (
        me.cur_as.load(Ordering::Acquire),
        me.cur_ht.load(Ordering::Acquire),
    );
    if cell.is_null() || ht.is_null() {
        return None;
    }
    // SAFETY: a trap from user mode that has not slept or switched since (this is the call's entry): the hart runs a thread of the process `cur_as` and
    // `cur_ht` name (`publish_running` or `activate_current_quiet` wrote them at the thread's last return to user mode, with interrupts off), and both
    // cells live while a thread of the process does (the process's `Arc` and `FBox`, freed only by its teardown after its last thread). The references
    // are used for this call only, by this thread, which is a thread of the process wherever it runs.
    let (aspace, ht) = unsafe { (&*cell, &*ht) };
    // (the word this hart last saw, **before** the flags: a kill, stop or suspend marks its state and then moves the word, as `futex_wait_quiet` reads it)
    let seen = me.attention_seen.load(Ordering::SeqCst);
    if aspace.attention().load() != seen
        || thread::stop_owed_own()
        || thread::interrupt_pending_own()
        || crate::percpu::owed(|_, o| o.is_pending())
    {
        return None;
    }
    Some(Ctx {
        aspace,
        ht,
        shared: obj_shared()?,
        timers: hot_timers()?,
        seen,
        moved: false,
        pid: me.cur_pid.load(Ordering::Relaxed),
        a3: None,
        table: crate::arch::aspace_current(),
    })
}

/// A hot call's outcome.
enum Out {
    /// Nothing changed: the full path makes the call.
    Fallback,
    /// The call's reply.
    Done(Reply),
    /// A `channel_call` whose request was queued and whose end is the full path's (`waits::call_reply`).
    CallCold(ksys::Call),
    /// A `channel_reply_wait` whose message was sent and whose wait is the full path's (`waits::reply_wait_wait`, its arguments).
    WaitCold([u64; 6]),
}

/// The hot calls that fell back to the full path (nothing changed), since boot: `debug_stat` 339 (OSP4 part 3).
pub static FALLBACKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The hot calls that ended on the full return (`full_tail`, the full path's), since boot: `debug_stat` 341.
pub static FULL_TAILS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The quiet path's entry for the calls [`is_hot`] names (the frame is past the call instruction). True: the call is complete and its reply is in the
/// frame (the thread may have slept and moved meanwhile). False: nothing was changed and the trap takes the full path.
pub fn hot_syscall(frame: &mut crate::trap::TrapFrame) -> bool {
    let done = hot_syscall_inner(frame);
    if !done {
        FALLBACKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    done
}

fn hot_syscall_inner(frame: &mut crate::trap::TrapFrame) -> bool {
    let n = frame.arg(17) as usize;
    let a = [
        frame.arg(10),
        frame.arg(11),
        frame.arg(12),
        frame.arg(13),
        frame.arg(14),
        frame.arg(15),
    ];
    if ksys::wide_argument_error(n, &a).is_some() {
        return false;
    }
    // (WN3, test kernels: the suite sends every hot call to the full path, `debug_stat` 444)
    #[cfg(feature = "fault-alloc")]
    if crate::heap::faultalloc::full_path() {
        return false;
    }
    // (T239: a hot call begins holding nothing: no lock of the order, no epoch section)
    debug_assert!(
        !klock::kdomain::pinned(),
        "a hot call entered holding a lock or a pin"
    );
    let Some(mut cx) = enter() else {
        return false;
    };
    // (AC6, KW1: the preemption points of this call are counted from here, as the full path counts them; a fallback's full path starts the count again)
    crate::percpu::this()
        .call_windows
        .store(0, core::sync::atomic::Ordering::Relaxed);
    // (KSC4: the process's own growth record, read before anything can switch: the call settles what it added to its table, as the full path does)
    let growth = super::trap::growth_for(frame);
    let mut ans = match take_answer() {
        Some(a) => a,
        None => return false,
    };
    let out = run(&mut cx, &mut ans, n, a);
    let done = match out {
        Out::Fallback => {
            give_answer(ans);
            // (a call that slept before it fell back, or was switched anywhere in it, leaves this hart's `cur_as`, `cur_ht` and `attention_seen` those of whatever it
            // published last, a process that may be gone: the full path that makes the call again from the start must not read them, `user::quiet_call_moved`)
            let me = crate::percpu::this();
            if cx.moved || me.cur_pid.load(Ordering::Relaxed) != cx.pid {
                me.quiet_moved.store(true, Ordering::Relaxed);
            }
            return false;
        }
        Out::Done(r) => r,
        cold => {
            give_answer(ans);
            cold_ends(frame, &cold, growth);
            return true;
        }
    };
    give_answer(ans);
    reply(frame, done);
    settle_handle_table(growth);
    tail(frame, &cx);
    windows_end();
    true
}

/// The ends of the calls whose rest is the full path's (a frame of its own: KT13).
#[inline(never)]
fn cold_ends(
    frame: &mut crate::trap::TrapFrame,
    out: &Out,
    growth: Option<&kcore::handle::Growth>,
) {
    match out {
        Out::CallCold(call) => cold_end(frame, call, growth),
        Out::WaitCold(wait) => wait_cold_end(frame, *wait, growth),
        Out::Fallback | Out::Done(_) => debug_assert!(false, "not a cold end"),
    }
}

/// The end of a call that ran cold (`Out::CallCold`): its reply, the settle, the full path's tail (its own frame: `hot_syscall_inner`'s is near the lint's bound).
#[inline(never)]
fn cold_end(
    frame: &mut crate::trap::TrapFrame,
    call: &ksys::Call,
    growth: Option<&kcore::handle::Growth>,
) {
    let r = call_cold(call);
    reply(frame, r);
    super::trap::no_need_left(0, frame);
    // (CALL3: the id of the call this one kept, or 0)
    frame.set_a3(thread::take_kept());
    settle_handle_table(growth);
    full_tail(frame);
    windows_end();
}

/// The end of a `channel_reply_wait` whose wait is the full path's (`Out::WaitCold`): as `cold_end` (a frame of its own).
#[inline(never)]
fn wait_cold_end(
    frame: &mut crate::trap::TrapFrame,
    wait: [u64; 6],
    growth: Option<&kcore::handle::Growth>,
) {
    // (WN3: the wait runs on the thread's own section, which nothing can refuse; `new_patient` only should the thread have none)
    let r = match super::call::CallCx::own_or_patient() {
        Ok(mut cx) => {
            let r = super::waits::reply_wait_wait(&mut cx, wait);
            super::call::call_end(cx);
            r
        }
        // (the process is being killed while the heap has no room for the call's section: the message is sent; the call ends with the status)
        Err(e) => {
            notify();
            thread::push_owed();
            Err((e, Some(0), Some(1)))
        }
    };
    reply(frame, r);
    super::trap::no_need_left(0, frame);
    settle_handle_table(growth);
    full_tail(frame);
    windows_end();
}

/// The preemption points of the call that ends here, for `debug_stat` 300 (AC6), on the hart the thread is on now (a switch carries its count).
fn windows_end() {
    let me = crate::percpu::this();
    me.last_call_windows.store(
        me.call_windows.load(core::sync::atomic::Ordering::Relaxed),
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// One call, by number (a frame of its own: each call's frame is its own, KT13).
#[inline(never)]
fn run(cx: &mut Ctx, ans: &mut Answer, n: usize, a: [u64; 6]) -> Out {
    match n {
        nr::CHANNEL_WRITE => channel_write_hot(cx, ans, a, false),
        nr::CHANNEL_READ => channel_read_hot(cx, ans, a),
        nr::CHANNEL_REPLY => channel_reply_hot(cx, ans, a, false),
        nr::CHANNEL_CALL => channel_call_hot(cx, ans, a),
        nr::CHANNEL_REPLY_WAIT => reply_wait_hot(cx, ans, a),
        nr::SOCKET_WRITE
        | nr::SOCKET_WRITEV
        | nr::SOCKET_READ
        | nr::SOCKET_READV
        | nr::SOCKET_SHUTDOWN => run_socket(cx, ans, n, a),
        nr::OBJECT_SIGNAL => simple_hot(cx, ans, |v, t| {
            hot::object_signal(v, t, Handle(a[0]), a[1] as u32, a[2] as u32).map(|()| (None, None))
        }),
        nr::OBJECT_SIGNAL_PEER => simple_hot(cx, ans, |v, t| {
            hot::object_signal_peer(v, t, Handle(a[0]), a[1] as u32, a[2] as u32)
                .map(|()| (None, None))
        }),
        nr::PORT_QUEUE => port_queue_hot(cx, ans, a),
        nr::PORT_WAIT_MANY => port_wait_hot(cx, ans, a),
        nr::OBJECT_WAIT => object_wait_hot(cx, ans, a, false),
        nr::OBJECT_WAIT_BYTES => object_wait_hot(cx, ans, a, true),
        _ => run_rest(cx, ans, n, a),
    }
}

/// `run`'s socket calls (a frame of its own, KT13).
#[inline(never)]
fn run_socket(cx: &mut Ctx, ans: &mut Answer, n: usize, a: [u64; 6]) -> Out {
    match n {
        nr::SOCKET_WRITE => socket_write_hot(cx, ans, a, false),
        nr::SOCKET_WRITEV => socket_write_hot(cx, ans, a, true),
        nr::SOCKET_READ => socket_read_hot(cx, ans, a, false),
        nr::SOCKET_READV => socket_read_hot(cx, ans, a, true),
        _ => simple_hot(cx, ans, |v, t| {
            hot::socket_shutdown(v, t, Handle(a[0]), a[1]).map(|()| (None, None))
        }),
    }
}

/// `run`'s other calls (a frame of its own, KT13: each arm's answer is a temporary of 64 bytes in the frame).
#[inline(never)]
fn run_rest(cx: &mut Ctx, ans: &mut Answer, n: usize, a: [u64; 6]) -> Out {
    match n {
        nr::HANDLE_CLOSE => close_hot(cx, ans, Handle(a[0])),
        nr::TIMER_SET => timer_set_hot(cx, ans, a),
        nr::CHANNEL_CREATE
        | nr::EVENT_CREATE
        | nr::PORT_CREATE
        | nr::TIMER_CREATE
        | nr::VMO_CREATE => create_hot(cx, ans, n, a),
        _ => thread_hot(cx, ans, n, a),
    }
}

/// This hart's answer, emptied and fitted for every wake a call can collect (an R point, before any lock: it allocates only to grow). `None`: no memory
/// (the full path).
fn take_answer() -> Option<kcore::fbox::FBox<Answer>> {
    let mut a = match crate::percpu::this().hot_ans.take() {
        Some(a) => a,
        None => new_answer()?,
    };
    a.clear();
    take_bufs_back(&mut a);
    if a.refit().is_err() {
        give_answer(a);
        return None;
    }
    thread::note_hot_bufs(|| a.has_bufs());
    Some(a)
}

/// This hart's spare buffers into `a`, if `a` has none. Allocates nothing. The caller notes what `a` then holds (`thread::note_hot_bufs`).
fn take_bufs_back(a: &mut Answer) {
    let cell = &crate::percpu::this().hot_bufs;
    if let Some(r) = cell.take() {
        if let Some(r) = a.put_bufs(r) {
            drop(cell.put(r));
        }
    }
}

/// The answer's buffers to this hart for a sleep: a sleeper holds none of them (`kcore::observe::NoteBufs`, some 12 KiB). A second set on the
/// hart is freed. The wakes it collected are made: a chain crosses no sleep.
fn give_bufs(a: &mut Answer) {
    debug_assert!(
        !a.has_wakes() && !a.needs_full_after(),
        "a call sleeps with its wakes or notes not acted on"
    );
    if let Some(r) = a.take_bufs() {
        thread::note_hot_bufs(|| false);
        drop(crate::percpu::this().hot_bufs.put(r));
    }
}

/// A hart's first answer (once per hart: kept after).
#[cold]
#[inline(never)]
fn new_answer() -> Option<kcore::fbox::FBox<Answer>> {
    kcore::fbox::FBox::try_new_with(Answer::new).ok()
}

/// The answer back to this hart (the hart's own if it has none; another is dropped, with no lock held).
fn give_answer(mut a: kcore::fbox::FBox<Answer>) {
    a.clear();
    thread::note_hot_bufs(|| false);
    drop(crate::percpu::this().hot_ans.put(a));
}

/// A `HotError` as the call's reply (`None`: `Full`, the full path).
fn reply_of(r: Result<(Option<u64>, Option<u64>), HotError>) -> Out {
    match r {
        Ok(x) => Out::Done(Ok(x)),
        Err(HotError::Status(s)) => Out::Done(fail(s)),
        Err(HotError::TooSmall { bytes, handles }) => Out::Done(Err((
            Status::BufferTooSmall,
            Some(bytes as u64),
            Some(handles as u64),
        ))),
        Err(HotError::Full(_)) => Out::Fallback,
    }
}

/// The wakes a call collected, made after its locks (W-SPEC amendment of 2026-12-04 item 2): the answer's threads (`sync`: a `channel_call` that
/// blocks next places them on this hart, L24), the answer's chain (the wakes that found no room), then what the full path must finish (the
/// bindings of moved handles whose objects have bindings, `Answer::gone`; references a failed copy could not give back, `Answer::release`), which it
/// does here, with no `OBJ0`, before the call returns (rare).
fn deliver(cx: &Ctx, ans: &mut Answer, sync: bool) {
    crate::heap::nofail(|| thread::wake_chain_quiet(ans, cx.shared.recs(), sync));
    if ans.needs_full_after() {
        finish_full(ans);
    }
    // (AVR1: a read made room in a pager's request channel that carried the flush mark: its refused requests are written now, with no lock held)
    let flush = ans.take_flush();
    ans.clear();
    if flush != 0 {
        super::pagers::flush_marked(flush);
    }
}

/// `finish_full` for a call that has no context (its process is being killed while the heap has no room for a section: `CallCx::new_patient` gave up): the
/// references it could not give back go on the thread's own list of destructions, which its end (or its next call's end) pays, and no reference is left
/// unpaid; the bindings of the handles it moved are not ended (a binding that outlives its handle, T61's old behaviour: `Registry::handle_gone` never promised
/// more, and the process's teardown ends the bindings of the handles it still holds).
#[cold]
#[inline(never)]
fn finish_without_cx(ans: &mut Answer) {
    drop(ans.take_gone());
    let Some(reg) = super::registry() else { return };
    let mut dying = thread::dying_get();
    reg.release_owed_later(ans, &mut dying);
    thread::dying_put(dying);
    // (the wakes the destructions collected, as a context's end makes them)
    crate::irq::off(|| {
        crate::heap::nofail(|| {
            thread::wake_chain(ans, reg.shared().recs());
        })
    });
}

/// `debug_stat` 461 (debug builds): the thread whose next `finish_full` finds its hart's spare buffers gone once it has paid, as when the payment
/// switched and another thread on that hart took them; and how many times one has.
#[cfg(debug_assertions)]
static LOSE_BUFS_OF: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(debug_assertions)]
static BUFS_LOST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub(super) fn lose_hart_bufs(arm: u64) -> u64 {
    #[cfg(debug_assertions)]
    {
        if arm == 0 {
            return BUFS_LOST.load(Ordering::Relaxed);
        }
        if arm == 2 {
            let me = thread::current();
            let _ = LOSE_BUFS_OF.compare_exchange(me, 0, Ordering::Relaxed, Ordering::Relaxed);
            return 1;
        }
        LOSE_BUFS_OF.store(thread::current(), Ordering::Relaxed);
        1
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = arm;
        0
    }
}

#[cfg(debug_assertions)]
fn lose_bufs_if_armed() {
    let me = thread::current();
    if LOSE_BUFS_OF
        .compare_exchange(me, 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        drop(crate::percpu::this().hot_bufs.take());
        BUFS_LOST.fetch_add(1, Ordering::Relaxed);
    }
}

/// The notes and references of a hot answer onto the context `cx`, and the answer's buffers back to this hart. Interrupts off. (The notes move to the
/// call's own answer, which stays the registry's own kind: the hart's section is kept for the next call.)
fn hand_over(cx: &mut super::call::CallCx, ans: &mut Answer) {
    let gone = ans.take_gone();
    {
        let mut objs = cx.objs();
        let mut v = objs.view();
        for &(o, t, h) in gone.iter() {
            v.handle_gone(o, t, h);
        }
    }
    ans.put_gone(gone);
    for &o in ans.release().iter() {
        cx.objs().release_later(o);
    }
    ans.clear();
    give_bufs(ans);
}

/// What a hot call left for the full path (`Answer::gone`, `Answer::release`), finished with **no `OBJ0`** (ORG4, B1; cold: a moved handle whose object has
/// bindings, a failed copy whose end was destroyed, a close the hot path does not destroy: `ipc::hot::close`). The call's answer becomes the answer of a call
/// context, and `call_end` is the end of that call: the bindings of the handles it moved end, each reference it could not give back goes on the thread's list of
/// destructions and is paid a slice at a time with a window between, then the reap of what a close may have ended (EX2, KSC4: a close watch fired), then `notify`.
#[cold]
#[inline(never)]
fn finish_full(ans: &mut Answer) {
    // (the thread's own section when the heap has no other, WN5, if its room takes the removed handles' notes: a hot write leaves one for each
    // handle it moved. Else wait for a section)
    let fits = ans.gone().len() <= kcore::observe::OWN_NOTES;
    // (HR2: the answer's buffers go back to the hart in the same stretch, interrupts off, that takes the section their contents move to: a thread is
    // charged for one of the two. While `new_patient_with` waits for a section it holds the buffers alone)
    let mut hand = |cx: &mut super::call::CallCx| hand_over(cx, ans);
    let made = if !fits {
        super::call::CallCx::new_patient_with(&mut hand)
    } else if let Ok(cx) = super::call::CallCx::new_with(&mut hand) {
        Ok(cx)
    } else if let Some(mut cx) = super::call::CallCx::own() {
        crate::irq::off(|| hand(&mut cx));
        Ok(cx)
    } else {
        super::call::CallCx::new_patient_with(&mut hand)
    };
    match made {
        Ok(cx) => {
            super::call::call_end(cx);
            #[cfg(debug_assertions)]
            lose_bufs_if_armed();
        }
        Err(_) => finish_without_cx(ans),
    }
    // (what the full path's call does after `syscall`, with no lock held: a vector's revoke and a device domain's destruction that the burial began are
    // completed by the device worker (IOMMU6, IOMMU7, ODV1), a dying VMO's pages and a pager's notice by the memory worker (OMM4); what is left here is the copy
    // sync; `msi_revoke_stops_the_vector` found the vector still live after a hot close. A switch it makes is seen by `tail`)
    super::calls::cow_sync();
}

/// The return to user mode of a hot call: with no lock when nothing asks for it (a switch a wake asked for is made here with no lock, as a quiet
/// sleep's; then the heap above its mark, nothing owed, and the thread's space still installed on this hart or installed again from its own record);
/// otherwise the full return.
fn tail(frame: &mut crate::trap::TrapFrame, cx: &Ctx) {
    // (a `channel_read`'s third result, CALL2: the reply id of the request it read)
    if let Some(id) = cx.a3 {
        frame.set_a3(id);
    }
    // (a switch anywhere in the call, one that set no `moved` included: the full path's release a close handed over has windows, `finish_full`, and a
    // switch there leaves this hart on the kernel's table or another process's, and its `cur_as` another process's. Returning to user mode without
    // installing the thread's own space made the instruction after the `ecall` fault for ever, each fault "resolved" in the space `cur_as` named: the
    // hang of `smp_churn_stress` at two harts. A switch clears `cur_pid`, so a value other than the entry's says the thread moved, interrupts off for
    // the read as `current_pid` does)
    let was = crate::irq::save_and_disable();
    // (and a table installed with no switch: `lifecycle::teardown` of a never-started child whose process handle was the closed one loads the kernel's
    // table, and a quiet return on it faulted at the instruction after the `ecall` for ever, each fault "resolved" in the space `cur_as` named: the
    // same hang at one hart)
    let switched = crate::percpu::this().cur_pid.load(Ordering::Relaxed) != cx.pid
        || cx.pid == 0
        || crate::arch::aspace_current() != cx.table;
    crate::irq::restore(was);
    // (a wake that asked this hart to switch: the switch with no lock, as a quiet sleep's; the thread may come back on another hart)
    let mut moved = cx.moved || switched;
    if thread::need_resched_pending() {
        thread::preempt_point();
        moved = true;
    }
    let quiet = !moved || activate_current_quiet(cx.seen);
    // (OMM4: a dying VMO's pages and a dirty notice are the memory worker's, queued by the section's end: neither sends a hot call down the full return. A queue made
    // with a lock held owes the worker's wake: made here, where none is; one load when nothing is owed)
    crate::deferred::kick_owed();
    if !quiet
        || crate::percpu::owed(|_, o| o.is_pending())
        || thread::need_resched_pending()
        || crate::heap::needs_service()
    {
        full_tail(frame);
    }
}

/// The full return to user mode (as the full syscall path's tail), with no object lock (OSP7): the switch, the owed syncs (each takes the locks
/// it needs), then `return_tail`.
fn full_tail(frame: &mut crate::trap::TrapFrame) {
    FULL_TAILS.fetch_add(1, Ordering::Relaxed);
    // (a thread this call woke onto this hart for a hand-off runs now, as after a quiet `futex_wake`)
    super::return_tail_after(frame, || {
        thread::switch_if_designated();
        super::calls::cow_sync();
    });
}

/// A call over the view and the caller's table read with no lock (`Lookup`), in one pin: `object_signal`, `socket_shutdown`.
#[inline(never)]
fn simple_hot(
    cx: &mut Ctx,
    ans: &mut Answer,
    f: impl FnOnce(
        &mut View<'_, ipc::KObj>,
        &dyn kcore::hview::Lookup,
    ) -> Result<(Option<u64>, Option<u64>), HotError>,
) -> Out {
    let r = {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        f(&mut v, cx.ht)
    };
    deliver(cx, ans, false);
    reply_of(r)
}

/// `len` bytes at `ptr` copied in with no lock but the caller's space and the memory locks (`trap::copy_in_chunked`: a window between pieces of a long
/// one, which may switch the thread). `None`: a failure of any kind (the full path reports it).
fn stage(cx: &mut Ctx, ptr: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if len > super::trap::COPY_CHUNK {
        cx.moved = true;
    }
    super::trap::copy_in_chunked(cx.aspace, ptr, len)
}

/// `n` handle numbers at `ptr` (eight bytes each), copied in before any lock.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: n <= MAX_MSG_HANDLES (checked by the callers), so n * 8 is small
fn stage_handles(cx: &mut Ctx, ptr: u64, n: usize) -> Option<Vec<Handle>> {
    let raw = stage(cx, ptr, n * 8)?;
    let mut v: Vec<Handle> = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.extend(
        raw.as_chunks::<8>()
            .0
            .iter()
            .map(|c| Handle(u64::from_le_bytes(*c))),
    );
    Some(v)
}

/// `bytes` copied out to `ptr` under the caller's space and the memory locks, in one piece (no window). A frame of its own (KT13).
#[inline(never)]
fn copy_out(cx: &Ctx, ptr: u64, bytes: &[u8]) -> Result<(), Status> {
    if bytes.is_empty() {
        return Ok(());
    }
    let _as = cx.aspace.lock();
    let mut mem = crate::vmofam::Session::local();
    let r = kcore::usercopy::copy_to_user_in(cx.aspace.held_mut(), &mut mem, ptr, bytes);
    drop(mem);
    r
}

/// A message's handle numbers copied out, eight bytes each (a frame of its own, KT13).
#[inline(never)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: a piece is at most 16 handles, so i * 8 + 8 <= 128; at + n <= handles.len()
fn copy_handles_out(cx: &Ctx, handles_at: u64, handles: &[Handle]) -> Result<(), Status> {
    // (on the stack, 16 numbers a piece: this runs under the caller's `HT`, where nothing is allocated, OSP4 part 3 review n9)
    let mut words = [0u8; 128];
    let mut at = 0usize;
    while at < handles.len() {
        let n = (handles.len() - at).min(16);
        for (i, h) in handles[at..at + n].iter().enumerate() {
            words[i * 8..i * 8 + 8].copy_from_slice(&h.0.to_le_bytes());
        }
        copy_out(cx, handles_at.wrapping_add(at as u64 * 8), &words[..n * 8])?;
        at += n;
    }
    Ok(())
}
/// `channel_write(ch, bytes, nbytes, handles, nhandles)`: the bytes and handle numbers staged, then the write under the caller's `HT` in one pin.
#[inline(never)]
fn channel_write_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6], sync: bool) -> Out {
    let (nbytes, nhandles) = (a[2] as usize, a[4] as usize);
    if nbytes > MAX_MSG_BYTES || nhandles > MAX_MSG_HANDLES {
        return Out::Fallback;
    }
    let Some(data) = stage(cx, a[1], nbytes) else {
        return Out::Fallback;
    };
    let Some(handles) = stage_handles(cx, a[3], nhandles) else {
        return Out::Fallback;
    };
    // (the room for the handles' entries before `HT`: nothing is allocated under it, review n9)
    let Ok(room) = hot::WriteRoom::new(nhandles) else {
        return Out::Fallback;
    };
    let r = {
        let mut g = cx.ht.lock();
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::channel_write_with(
            &mut v,
            &mut g,
            Handle(a[0]),
            data,
            room,
            &handles,
            &mut kmem::lazy_jobs(),
        )
    };
    // (`sync`: a `channel_reply_wait`, whose caller waits next: the woken thread runs on this hart, L24)
    deliver(cx, ans, sync && r.is_ok());
    reply_of(r.map(|()| (None, None)))
}

/// `channel_reply(ch, reply_id, bytes, nbytes, handles, nhandles)` (CALL2): the bytes and handle numbers staged, then the reply staged in the call's record under
/// the caller's `HT` in one pin, its caller woken in the same take (`hot::channel_reply`). CALLER_GONE closes the handles; the lend of the call's reader ends
/// after the take. `sync`: a `channel_reply_wait`, whose caller waits next (L24).
#[inline(never)]
fn channel_reply_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6], sync: bool) -> Out {
    let Some((data, handles, room)) = reply_staged_args(cx, a) else {
        return Out::Fallback;
    };
    let r = reply_locked(cx, ans, (Handle(a[0]), a[1]), (data, room), &handles);
    deliver(cx, ans, sync && r.is_ok());
    reply_of(r.map(|()| (None, None)))
}

/// `channel_reply`'s bytes and handle numbers staged, and the room for the handles' entries (before `HT`: nothing is allocated under it). `None`: the full path
/// makes the call (too large, or a copy or an allocation that failed). A frame of its own (KT13).
#[inline(never)]
fn reply_staged_args(cx: &mut Ctx, a: [u64; 6]) -> Option<(Vec<u8>, Vec<Handle>, hot::WriteRoom)> {
    let (nbytes, nhandles) = (a[3] as usize, a[5] as usize);
    if nbytes > MAX_MSG_BYTES || nhandles > MAX_MSG_HANDLES {
        return None;
    }
    let data = stage(cx, a[2], nbytes)?;
    let handles = stage_handles(cx, a[4], nhandles)?;
    let room = hot::WriteRoom::new(nhandles).ok()?;
    Some((data, handles, room))
}

/// The reply staged in its call's record under the caller's `HT`, in one pin. A frame of its own (KT13).
#[inline(never)]
fn reply_locked(
    cx: &Ctx,
    ans: &mut Answer,
    (ch, id): (Handle, u64),
    (data, room): (Vec<u8>, hot::WriteRoom),
    handles: &[Handle],
) -> Result<(), HotError> {
    // (the lend of the call's reader ends after `HT` and the pin are given up: the revoke takes the priority-inheritance locks, which a per-call path does not take
    // under `HT` for no reason, CONCURRENCY rule 8)
    let mut ended = None;
    let r = {
        let mut g = cx.ht.lock();
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::channel_reply(
            &mut v,
            &mut g,
            ch,
            id,
            (data, room),
            handles,
            &mut kmem::lazy_jobs(),
            &mut |tid, call_no| ended = Some((tid, call_no)),
        )
    };
    if let Some((tid, call_no)) = ended {
        thread::pi_call_replied(tid as Tid, call_no);
    }
    r
}

/// `channel_reply_wait(record, size)` with no `OBJ0` (IPF1, OD364): the record staged, the write as `channel_write_hot` makes it (one section of the
/// pair), then `port_wait_many` as `port_wait_hot` makes it. Before the message is queued every failure of the machinery is a fallback; after it the
/// call never falls back (the message would be sent twice): the wait's cold end is the full path's wait alone ([`Out::WaitCold`]).
#[inline(never)]
fn reply_wait_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let Some(rw) = reply_wait_staged(cx, a) else {
        return Out::Fallback;
    };
    // (CALL2: a record with a reply id answers that call: the write half is a `channel_reply`)
    let sent = if rw.reply_id != 0 {
        channel_reply_hot(cx, ans, rw.reply_args(), true)
    } else {
        channel_write_hot(cx, ans, rw.write, true)
    };
    match sent {
        Out::Done(Ok(_)) => reply_wait_then(cx, ans, rw.wait),
        Out::Done(Err((s, _, _))) => Out::Done(Err((s, Some(0), Some(0)))),
        other => other,
    }
}

/// `channel_reply_wait`'s wait, its message sent. A frame of its own (KT13).
#[inline(never)]
fn reply_wait_then(cx: &mut Ctx, ans: &mut Answer, wait: [u64; 6]) -> Out {
    #[cfg(feature = "fault-alloc")]
    crate::heap::faultalloc::at_wait_half();
    match port_wait_hot(cx, ans, wait) {
        Out::Done(r) => {
            // (the thread the message woke was placed here for a hand-off: if this call did not block, the other harts are offered it, L24)
            thread::push_owed();
            Out::Done(match r {
                Ok((n, _)) => Ok((n, Some(1))),
                Err((s, _, _)) => Err((s, Some(0), Some(1))),
            })
        }
        _ => Out::WaitCold(wait),
    }
}

/// `channel_reply_wait`'s record copied in (`None`: the full path reads it and reports). A frame of its own (KT13).
#[inline(never)]
fn reply_wait_staged(cx: &mut Ctx, a: [u64; 6]) -> Option<ksys::ReplyWait> {
    let len = kcore::usercopy::versioned_fit(a[1], abi::reply_wait::BYTES_V1).ok()?;
    let raw = stage(cx, a[0], len)?;
    let raw = kcore::usercopy::versioned_finish(raw, abi::reply_wait::BYTES_V2).ok()?;
    Some(ksys::reply_wait_args(&raw))
}

/// `channel_read(ch, bytes, max_bytes, handles, max_handles)`: the hot read ([`read_message`]); a call request read lends its caller's priority to this thread
/// after the read's section, with no object lock (DC1), and its reply id is returned in `a3` (`Ctx::a3`, CALL2). A copy that failed put everything back: the
/// full path makes the read again and reports the error.
#[inline(never)]
fn channel_read_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    if a[5] != 0 {
        // (IPK3: a flag, PEEK or a bit no call knows: the full path peeks or refuses)
        return Out::Fallback;
    }
    let (bytes_at, max_bytes, handles_at, max_handles) = (a[1], a[2] as usize, a[3], a[4] as usize);
    let me = thread::current();
    // (CALL3: the request this read takes records its reader, for a resume to lend to it again)
    ans.set_reader(me as u64);
    let mut fallback = false;
    let mut id = 0u64;
    let r = read_message(
        cx,
        ans,
        (Handle(a[0]), 0),
        (bytes_at, handles_at),
        (max_bytes, max_handles),
        &mut fallback,
        (true, &mut |tag| {
            id = tag.id;
            thread::pi_donate_for_call(tag.tid as Tid, tag.call_no, me)
        }),
    );
    cx.a3 = Some(if r.is_ok() { id } else { 0 });
    deliver(cx, ans, false);
    if fallback {
        return Out::Fallback;
    }
    reply_of(r)
}

/// A hot channel read (of a request, a message, or a call's reply). **A call's reply and a call's request are taken in one section** of the pair
/// (IPF1, OD326 (5): `hot::read_once`), their handles into the table hidden in it and published after the copy, their bytes copied with no lock.
/// Any other message is read in three steps (OSP4 part 3, OD321): the take (the
/// message held, its bytes out); the copy of the bytes with **no lock held** (in pieces, with a window between: the thread may
/// move); then, for a message with handles, the caller's `HT` and one pin from their take-out of the message to their insert (SW1), their numbers
/// written with `HT` alone held (at most `MAX_MSG_HANDLES` words); then the commit in a pin of its own. `fallback` says the call must go to the full
/// path with nothing taken (a copy failed, or the caller was marked during it: the message was put back, first).
#[allow(clippy::too_many_arguments)]
fn read_message(
    cx: &mut Ctx,
    ans: &mut Answer,
    (ch, reply): (Handle, u64),
    (bytes_at, handles_at): (u64, u64),
    (max_bytes, max_handles): (usize, usize),
    fallback: &mut bool,
    (calls_only, donate): (bool, &mut dyn FnMut(CallTag)),
) -> Result<(Option<u64>, Option<u64>), HotError> {
    let max = (
        max_bytes.min(MAX_MSG_BYTES),
        max_handles.min(MAX_MSG_HANDLES),
    );
    let mut held = None;
    let whole = read_one_section(
        cx,
        ans,
        (ch, reply, max, calls_only),
        (bytes_at, handles_at),
        fallback,
        (&mut *donate, &mut held),
    );
    match whole {
        Ok(Some(counts)) => Ok(counts),
        Ok(None) => read_held_on(cx, ans, &mut held, (bytes_at, handles_at), fallback, donate),
        // (the end is not as its hint said, or the table had no room made: read it the held way, which takes the end's lock first)
        Err(HotError::Full(_)) => read_held_way(
            cx,
            ans,
            (ch, reply, max),
            (bytes_at, handles_at),
            fallback,
            donate,
        ),
        Err(e) => Err(e),
    }
}

/// The rest of a read whose one section held the message. A frame of its own (KT13).
#[inline(never)]
fn read_held_on(
    cx: &mut Ctx,
    ans: &mut Answer,
    held: &mut Option<hot::HeldRead>,
    at: (u64, u64),
    fallback: &mut bool,
    donate: &mut Lend<'_>,
) -> Result<Counts, HotError> {
    match held.take() {
        Some(h) => read_held(cx, ans, h, at, fallback, donate),
        None => Err(Status::BadState.into()),
    }
}

/// A read the held way from the start. A frame of its own (KT13).
#[inline(never)]
fn read_held_way(
    cx: &mut Ctx,
    ans: &mut Answer,
    (ch, reply, max): (Handle, u64, (usize, usize)),
    at: (u64, u64),
    fallback: &mut bool,
    donate: &mut Lend<'_>,
) -> Result<Counts, HotError> {
    // (a match, not `?`: the frame keeps one copy of the held read, KT13)
    match read_take(cx, ans, (ch, reply), max) {
        Ok(held) => read_held(cx, ans, held, at, fallback, donate),
        Err(e) => Err(e),
    }
}

/// What lends a call request's caller to the reader (DC1).
type Lend<'a> = dyn FnMut(CallTag) + 'a;

/// A read's two counts (bytes, handles).
type Counts = (Option<u64>, Option<u64>);

/// The read by one section of the pair (`hot::read_once`): the message taken whole and ended (its counts), or held by that section (`None`, the held
/// read in `held`, for [`read_held`]). `Full`: nothing changed, read it the held way. A frame of its own (KT13).
#[inline(never)]
fn read_one_section(
    cx: &mut Ctx,
    ans: &mut Answer,
    (ch, reply, max, calls_only): (Handle, u64, (usize, usize), bool),
    (bytes_at, handles_at): (u64, u64),
    fallback: &mut bool,
    (donate, held): (&mut Lend<'_>, &mut Option<hot::HeldRead>),
) -> Result<Option<Counts>, HotError> {
    let ask = hot::OnceAsk {
        reply: (reply != 0).then_some(reply),
        max,
        calls_only,
    };
    let mut read = hot::OnceRead::new();
    take_once(cx, ans, ch, &ask, &mut read)?;
    if read.held_into(held) {
        return Ok(None);
    }
    once_finish(cx, ans, &mut read, (bytes_at, handles_at), fallback, donate).map(Some)
}

/// The one section of a hot read (`hot::read_once`), in a pin; for a read that may get handles (`hot::once_wants_table`), under the caller's `HT` as
/// well (they go into the table hidden in the take's epoch section, SW1). A frame of its own (KT13).
#[inline(never)]
fn take_once(
    cx: &Ctx,
    ans: &mut Answer,
    ch: Handle,
    ask: &hot::OnceAsk,
    read: &mut hot::OnceRead,
) -> Result<(), HotError> {
    let (end, handles) = {
        let _pin = klock::kdomain::pin();
        let v = View::new(cx.shared, cx.timers, ans);
        let end = hot::once_end(&v, cx.ht, ch)?;
        (end, hot::once_wants_table(&v, end, ask.max.1))
    };
    let mut table = handles.then(|| cx.ht.lock());
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    hot::read_once(
        &mut v,
        table.as_deref_mut(),
        end,
        ask,
        &mut kmem::lazy_jobs(),
        read,
    )
}

/// A message taken whole: its bytes and its handles' numbers copied out with no lock but the caller's space, then the handles published, the charge
/// given back and, for a call request, the caller's priority lent (DC1: after the section, no object lock held). A copy that failed puts the message
/// back and sends the call to the full path (`fallback`). The message is taken: a mark or an interrupt that arrived meanwhile does not undo it. A
/// frame of its own (KT13).
#[inline(never)]
fn once_finish(
    cx: &mut Ctx,
    ans: &mut Answer,
    read: &mut hot::OnceRead,
    (bytes_at, handles_at): (u64, u64),
    fallback: &mut bool,
    donate: &mut Lend<'_>,
) -> Result<Counts, HotError> {
    // (the take may have woken a writer, and a long copy has preemption points: the wakes are made first)
    if read.data().len() > super::trap::COPY_CHUNK {
        wake_before_copy(cx, ans);
    }
    if copy_out_chunked(cx, bytes_at, read.data()).is_err()
        || copy_handles_out(cx, handles_at, read.handles()).is_err()
    {
        *fallback = true;
        once_restore(cx, ans, read);
        return Err(Status::BadState.into());
    }
    let rx = once_done(cx, ans, read);
    if let Some(lent) = rx.lent {
        donate(lent);
    }
    Ok((Some(rx.data.len() as u64), Some(rx.handles.len() as u64)))
}

/// `OnceRead::done`, under `HT` if it has handles to publish. A frame of its own (KT13).
#[inline(never)]
fn once_done(cx: &Ctx, ans: &mut Answer, read: &mut hot::OnceRead) -> kcore::ipc::Received {
    let mut table = (!read.handles().is_empty()).then(|| cx.ht.lock());
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    read.done(&mut v, table.as_deref_mut(), &mut kmem::lazy_jobs())
}

/// A message taken whole put back (`OnceRead::restore`), under `HT` if it has handles. A frame of its own (KT13).
#[inline(never)]
fn once_restore(cx: &Ctx, ans: &mut Answer, read: &mut hot::OnceRead) {
    let mut table = (!read.handles().is_empty()).then(|| cx.ht.lock());
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    read.restore(&mut v, table.as_deref_mut(), &mut kmem::lazy_jobs());
}

/// The take of a hot read, in one pin with no `HT` (the table's room is looked at under its `HT` when the handles move: a full table then puts the
/// message back, QUOTA). A frame of its own (KT13).
#[inline(never)]
fn read_take(
    cx: &Ctx,
    ans: &mut Answer,
    (ch, reply): (Handle, u64),
    max: (usize, usize),
) -> Result<hot::HeldRead, HotError> {
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    hot::read_begin(
        &mut v,
        cx.ht,
        ch,
        (reply != 0).then_some(reply),
        max,
        usize::MAX,
    )
}

/// A hot read after its take: the bytes copied with no lock held, the handles moved, the commit. A copy that fails, or a mark of the process or an
/// interrupt during it, puts the message back and sends the call to the full path (`fallback`). A frame of its own (KT13).
#[inline(never)]
fn read_held(
    cx: &mut Ctx,
    ans: &mut Answer,
    held: hot::HeldRead,
    (bytes_at, handles_at): (u64, u64),
    fallback: &mut bool,
    donate: &mut dyn FnMut(CallTag),
) -> Result<(Option<u64>, Option<u64>), HotError> {
    // (QUOTA before any byte reaches the caller's buffer, as the full path orders it (its take looks at the table's room): the take had no `HT`, so a
    // message with handles looks at the room here, under `HT`, before the copy; the move looks again: OSP4 part 3, review n8)
    if held.handles() > 0 && cx.ht.with_table(|t| t.room()) < held.handles() {
        read_abort(cx, ans, held);
        return Err(Status::Quota.into());
    }
    // (the take may have woken a writer, and a long copy has preemption points: the wakes are made first)
    if held.data().len() > super::trap::COPY_CHUNK {
        wake_before_copy(cx, ans);
    }
    if copy_out_chunked(cx, bytes_at, held.data()).is_err() || cx.disturbed() {
        *fallback = true;
        read_abort(cx, ans, held);
        return Err(Status::BadState.into());
    }
    read_finish(cx, ans, held, handles_at, fallback, donate)
}

/// A hot read whose bytes were copied: its handles moved (if it has any), then its commit. A frame of its own (KT13).
#[inline(never)]
fn read_finish(
    cx: &Ctx,
    ans: &mut Answer,
    held: hot::HeldRead,
    handles_at: u64,
    fallback: &mut bool,
    donate: &mut dyn FnMut(CallTag),
) -> Result<(Option<u64>, Option<u64>), HotError> {
    if held.handles() == 0 {
        return read_commit(cx, ans, held, donate);
    }
    match move_handles(cx, ans, held, handles_at, fallback) {
        Ok(held) => read_commit(cx, ans, held, donate),
        Err(e) => Err(e),
    }
}

/// A hot read ended with nothing taken, in a pin of its own. A frame of its own (KT13).
#[inline(never)]
fn read_abort(cx: &Ctx, ans: &mut Answer, held: hot::HeldRead) {
    let _pin = klock::kdomain::pin();
    held.abort(&mut View::new(cx.shared, cx.timers, ans));
}

/// A hot read's commit, in a pin of its own: the counts the call answers. A frame of its own (KT13).
#[inline(never)]
fn read_commit(
    cx: &Ctx,
    ans: &mut Answer,
    held: hot::HeldRead,
    donate: &mut dyn FnMut(CallTag),
) -> Result<(Option<u64>, Option<u64>), HotError> {
    let rx = {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        held.commit(&mut v, &mut kmem::lazy_jobs(), donate)
    };
    Ok((Some(rx.data.len() as u64), Some(rx.handles.len() as u64)))
}

/// A held read's handles into the caller's table, under its `HT` (taken here, before any object lock): their take-out of the message and their insert
/// in one pin (SW1), their numbers written after the pin ends (the put-back of a failed write in a new one). A frame of its own (KT13).
#[inline(never)]
fn move_handles(
    cx: &Ctx,
    ans: &mut Answer,
    mut held: hot::HeldRead,
    handles_at: u64,
    fallback: &mut bool,
) -> Result<hot::HeldRead, HotError> {
    // (the list of their numbers made before `HT`, review n9; no memory: the message goes back and the full path reads it)
    if held.reserve_handles().is_err() {
        *fallback = true;
        read_abort(cx, ans, held);
        return Err(Status::NoMemory.into());
    }
    let mut g = cx.ht.lock();
    let mut pin = Some(klock::kdomain::pin());
    let mut v = View::new(cx.shared, cx.timers, ans);
    let r = held.move_handles(&mut v, &mut g, |hs| {
        drop(pin.take());
        let r = copy_handles_out(cx, handles_at, hs);
        *fallback = r.is_err();
        // (a new section for a put-back, which moves the handles back into the message in one pin, SW1)
        pin = Some(klock::kdomain::pin());
        r
    });
    drop(pin);
    drop(g);
    r
}

/// `bytes` copied out to `ptr` with no lock but the caller's space and the memory locks, in `COPY_CHUNK` pieces with an interrupts window between them
/// (T206: a long one may switch the thread, `cx.moved`).
#[inline(never)]
fn copy_out_chunked(cx: &mut Ctx, ptr: u64, bytes: &[u8]) -> Result<(), Status> {
    let (r, moved) = copy_out_pieces(cx, ptr, bytes);
    cx.moved |= moved;
    r
}

/// [`copy_out_chunked`] for a caller that holds `cx` shared (the socket read's copy, inside its view): the result, and whether a window was passed (the
/// thread may have switched).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at < len in the loop, n <= len - at, so at + n <= len
fn copy_out_pieces(cx: &Ctx, ptr: u64, bytes: &[u8]) -> (Result<(), Status>, bool) {
    let len = bytes.len();
    let mut at = 0usize;
    let mut moved = false;
    while at < len {
        let n = super::trap::COPY_CHUNK.min(len - at);
        let Some(part) = bytes.get(at..at + n) else {
            return (Err(Status::InvalidArgs), moved);
        };
        let Some(to) = ptr.checked_add(at as u64) else {
            return (Err(Status::InvalidArgs), moved);
        };
        if let Err(e) = copy_out(cx, to, part) {
            return (Err(e), moved);
        }
        at += n;
        if at < len {
            crate::irq::window();
            moved = true;
        }
    }
    (Ok(()), moved)
}

/// The wakes a hot call's take collected, made before its copy out: the copy has preemption points, and a wake crosses none. A frame of its own (KT13).
#[inline(never)]
fn wake_before_copy(cx: &Ctx, ans: &mut Answer) {
    crate::heap::nofail(|| thread::wake_chain_quiet(ans, cx.shared.recs(), false));
}

/// The record of `socket_readv` or `socket_writev` and its vector, copied in before any lock: the flags, the buffers and their total. `None` for anything the full path
/// reports in its own order (a record that is not the right size or version, a count over the limit, a total over `SOCKET_IO_MAX`, memory that is not the caller's,
/// no heap for the vector). The vector is read once (IPK3).
#[inline(never)]
fn hot_vector(cx: &mut Ctx, a: [u64; 6]) -> Option<(u64, Vec<kcore::iov::Iov>, usize)> {
    use abi::socket_vec as sv;
    let rec = stage(cx, a[1], sv::ARGS_BYTES)?;
    let args = kcore::iov::parse_args(&rec, a[2]).ok()?;
    let mut iov: Vec<kcore::iov::Iov> = Vec::new();
    crate::heap::transient(|| iov.try_reserve_exact(args.count)).ok()?;
    if args.count == 0 {
        return Some((args.flags, iov, 0));
    }
    let raw = stage(cx, args.iov, args.count.saturating_mul(sv::IOV_BYTES))?;
    let total = kcore::iov::parse_iov(&raw, abi::limits::SOCKET_IO_MAX, &mut iov).ok()?;
    Some((args.flags, iov, total))
}

/// The copy-in of a socket write's bytes, a page's worth at a time (IPK2), with no lock held: the pin the call holds is let go for each copy and taken again
/// (as a socket read's copy-out does), and a window of interrupts is opened between pieces, so no stretch is as long as the write. The bytes are the joined
/// buffers of the call's vector (IPK3: a plain write's is one).
struct UserFill<'a> {
    cx: &'a Ctx,
    cur: kcore::iov::Cursor<'a>,
    pin: &'a mut Option<klock::kdomain::Section>,
    /// A window was opened (the thread may have been switched).
    moved: bool,
}

impl kcore::ipc::WriteFill for UserFill<'_> {
    fn fill(&mut self, at: usize, n: usize, out: &mut Vec<u8>) -> bool {
        drop(self.pin.take());
        if at > 0 {
            crate::irq::window();
            self.moved = true;
        }
        let cx = self.cx;
        let ok = self.cur.gather(at as u64, n, out, |addr, k, out| {
            super::trap::copy_in_append(cx.aspace, addr, k, out)
        });
        *self.pin = Some(klock::kdomain::pin());
        ok
    }
}

/// A socket write's flags, buffers and total length (a plain write's are in the registers). `None`: the full path's (see `hot_vector`; a total over `SOCKET_IO_MAX`).
#[inline(never)]
fn write_input(
    cx: &mut Ctx,
    a: [u64; 6],
    vectored: bool,
) -> Option<(u64, Vec<kcore::iov::Iov>, usize)> {
    // (OQ2: a write that carries a handle, `socket_writev`'s fourth argument, is the full path's: its record is queued with the bytes and the table's)
    if vectored && a[3] != 0 {
        return None;
    }
    let (flags, iov, len) = if vectored {
        hot_vector(cx, a)?
    } else {
        (a[3], Vec::new(), a[2] as usize)
    };
    (len <= abi::limits::SOCKET_IO_MAX).then_some((flags, iov, len))
}

/// A socket read's buffers and total length: the full path's for a PEEK, an unknown flag or anything `hot_vector` leaves to it.
#[inline(never)]
fn read_input(cx: &mut Ctx, a: [u64; 6], vectored: bool) -> Option<(Vec<kcore::iov::Iov>, usize)> {
    if !vectored {
        return Some((Vec::new(), a[2] as usize));
    }
    let (flags, iov, total) = hot_vector(cx, a)?;
    // (PEEK and RIGHTS are the full path's: a hot read has no flags)
    (flags == 0).then_some((iov, total))
}

/// `socket_write(h, bytes, n, flags)` or `socket_writev(h, args, size)`: the bytes staged page by page with no lock, the write in one take of the pair (the caller's
/// table is only read). The copy failing, or the queue's map having no room made for the pages, is the full path's.
#[inline(never)]
fn socket_write_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6], vectored: bool) -> Out {
    let Some((flags, iov, len)) = write_input(cx, a, vectored) else {
        return Out::Fallback;
    };
    let one = [kcore::iov::Iov {
        ptr: a[1],
        len: a[2],
    }];
    let cur = kcore::iov::Cursor::new(if vectored { &iov } else { &one });
    let mut pin = Some(klock::kdomain::pin());
    let mut fill = UserFill {
        cx,
        cur,
        pin: &mut pin,
        moved: false,
    };
    let r = {
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::socket_write(
            &mut v,
            cx.ht,
            Handle(a[0]),
            (len, flags),
            &mut fill,
            &mut kmem::lazy_jobs(),
        )
    };
    let moved = fill.moved;
    drop(pin);
    cx.moved |= moved;
    deliver(cx, ans, false);
    reply_of(r.map(|n| (Some(n as u64), None)))
}

/// A claimed read's bytes copied to the buffers `segs`, with no lock held, in `COPY_CHUNK` pieces with a window between (as the channel read's copy: a 64 KiB read is
/// not one stretch with interrupts off); `moved` is set when a window was opened (a frame of its own: KT13).
#[inline(never)]
fn hot_scatter(
    cx: &Ctx,
    claim: &ipc::ReadClaim,
    segs: &[kcore::iov::Iov],
    moved: &mut bool,
) -> Result<(), Status> {
    let mut cur = kcore::iov::Cursor::new(segs);
    let mut at = 0u64;
    let mut since = 0usize;
    for part in claim.slices() {
        cur.scatter(
            at,
            part,
            |addr, bytes| {
                let (r, m) = copy_out_pieces(cx, addr, bytes);
                *moved |= m;
                r
            },
            Status::InvalidArgs,
        )?;
        at = at.wrapping_add(part.len() as u64);
        since = since.saturating_add(part.len());
        if since >= super::trap::COPY_CHUNK && at < claim.n() as u64 {
            crate::irq::window();
            *moved = true;
            since = 0;
        }
    }
    Ok(())
}

/// `socket_read(h, buf, max)` or `socket_readv(h, args, size)`: the end's pages taken out of its queue, copied out to the buffers with no lock, then taken for good
/// (a failed copy puts them back: the full path reports it). A PEEK is the full path's.
#[inline(never)]
fn socket_read_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6], vectored: bool) -> Out {
    let Some((iov, max)) = read_input(cx, a, vectored) else {
        return Out::Fallback;
    };
    let one = [kcore::iov::Iov {
        ptr: a[1],
        len: a[2],
    }];
    let segs: &[kcore::iov::Iov] = if vectored { &iov } else { &one };
    let mut copy_failed = false;
    let mut moved = false;
    let r = {
        let mut pin = Some(klock::kdomain::pin());
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::socket_read(
            &mut v,
            cx.ht,
            Handle(a[0]),
            max,
            &mut kmem::lazy_jobs(),
            |v, claim| {
                drop(pin.take());
                // (the take may have woken a writer, and a long copy has preemption points: the wakes are made first)
                if claim.n() > super::trap::COPY_CHUNK {
                    wake_before_copy(cx, v.answer());
                }
                // (in `COPY_CHUNK` pieces with a window between, as the channel read's copy: a 64 KiB read is not one stretch with interrupts off)
                let res = hot_scatter(cx, claim, segs, &mut moved);
                if res.is_err() {
                    copy_failed = true;
                }
                // (a new section for the commit, which looks the end up again, or the abort)
                pin = Some(klock::kdomain::pin());
                res
            },
        )
    };
    cx.moved |= moved;
    deliver(cx, ans, false);
    if copy_failed {
        return Out::Fallback;
    }
    reply_of(r.map(|n| (Some(n as u64), None)))
}

/// `port_queue(port, key, p0, p1, p2, p3)`: the payload is in the registers.
#[inline(never)]
fn port_queue_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let mut payload = [0u8; abi::port_packet::PAYLOAD_BYTES];
    for (d, w) in payload
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(a[2..6].iter())
    {
        *d = w.to_le_bytes();
    }
    simple_hot(cx, ans, |v, t| {
        hot::port_queue(v, t, Handle(a[0]), a[1], payload, &mut kmem::lazy_jobs())
            .map(|()| (None, None))
    })
}

/// `timer_set(timer, ptr, size)` on the monotonic clock (OSP7): the record copied in before any lock and checked as the full path checks it; anything
/// but a well-formed monotonic record with no subject is the full path's (it reports the record's errors in its order, after the handle's), as is a timer
/// on a CPU clock now. Then one take of the timer's `OBJ` (and its hart queues' `TIMERQ`s), and this hart's timer armed again for it.
#[inline(never)]
fn timer_set_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let Some(spec) = timer_record(cx, a[1], a[2]) else {
        return Out::Fallback;
    };
    let env = thread::timer_env(nr::TIMER_SET);
    let out = simple_hot(cx, ans, |v, t| {
        hot::timer_set(v, t, Handle(a[0]), &env, spec).map(|()| (None, None))
    });
    if matches!(out, Out::Done(Ok(_))) {
        // (the timer is homed on this hart and may be due before whatever its hardware timer was armed for: armed again, as the full path's set)
        thread::timer_call_done();
    }
    out
}

/// A `timer_set` record at `ptr` of `size` bytes, read with no lock and checked as `ksys::timer_set_read` checks it, when it is a monotonic one with no
/// subject; `None` for anything else (the full path's). A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::indexing_slicing)] // INVARIANT: the record's words are `abi::timer::V2_WORDS` (6), read at indices below 6
fn timer_record(cx: &mut Ctx, ptr: u64, size: u64) -> Option<kcore::timer::Spec> {
    use abi::timer as tm;
    let len = kcore::usercopy::versioned_fit(size, tm::MIN_BYTES).ok()?;
    let raw = kcore::usercopy::versioned_finish(stage(cx, ptr, len)?, tm::BYTES).ok()?;
    let mut w = [0u64; tm::V2_WORDS];
    for (x, c) in w.iter_mut().zip(raw.as_chunks::<8>().0) {
        *x = u64::from_le_bytes(*c);
    }
    if w[4] & !tm::FLAGS_KNOWN != 0 || w[0] != tm::CLOCK_MONOTONIC || w[5] != 0 {
        return None;
    }
    Some(kcore::timer::Spec {
        clock: w[0],
        deadline: w[1],
        period: w[2],
        slack: (w[3] != tm::SLACK_KEEP).then_some(w[3]),
    })
}

/// Sleep with no lock until record `rec` is woken (its registration gone, looked at under the list's lock after the thread prepared to block: PK1),
/// the deadline, or a mark of the process or an interrupt; then its registration is forgotten. True when the wait ended for a mark or an interrupt (the
/// caller's fallback).
fn sleep_registered(cx: &mut Ctx, ans: &mut Answer, rec: u32, deadline: u64) -> bool {
    sleep_unlisted(cx, ans, rec, deadline);
    let mut v = View::new(cx.shared, cx.timers, ans);
    v.forget(rec);
    cx.disturbed()
}

/// [`sleep_registered`]'s sleep alone: the registration is the caller's to end.
fn sleep_unlisted(cx: &mut Ctx, ans: &mut Answer, rec: u32, deadline: u64) {
    cx.moved = true;
    // (a woken wait makes nothing: what it wakes later goes on the answer's chain, and the room it gets back below is one a hart has spare)
    give_bufs(ans);
    {
        let v = View::new(cx.shared, cx.timers, ans);
        let c: &Ctx = cx;
        // (the look takes no lock, IPF1: the thread prepared to block first, so whoever unlinks the record after the look finds it prepared)
        thread::wait_deadline_futex_quiet(|| c.disturbed() || !v.listed_now(rec), deadline);
    }
    take_bufs_back(ans);
    thread::note_hot_bufs(|| ans.has_bufs());
}

/// The signals the state of the object `h` names derives, in one pin (`None`: `h` names nothing live).
#[inline(never)]
fn signals_of(cx: &Ctx, ans: &mut Answer, h: Handle, min: u64) -> Option<u32> {
    let _pin = klock::kdomain::pin();
    let e = cx.ht.get(h).ok()?;
    // (the word the object's state derives, as the full path decides and reports by (`ksys::object_wait_report`), not the stored word, which may lag it
    // between a full-path mutation and its settle; the registration then looks at the stored word under the lock, PK1: OSP4 part 3, review n7)
    View::new(cx.shared, cx.timers, ans).derived_signals_min(e.obj, min)
}
/// Record `rec`'s wait on what `h` names, under the object's lock in one pin (PK1): true, registered; false, the predicate already holds.
#[inline(never)]
fn register(
    cx: &Ctx,
    ans: &mut Answer,
    h: Handle,
    rec: u32,
    kind: ObsKind,
) -> Result<bool, HotError> {
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    hot::wait_register(&mut v, cx.ht, h, rec, kind)
}

/// The thread a thread call names (`ksys::thread_target`'s checks, with no `UserState`): handle 0 is the calling thread; else the handle (kind THREAD, rights
/// `MANAGE`) resolved in the caller's table with no lock beyond the object's own, and the target live: its record is in the table with a part of the
/// handle's process that has not ended. `Err` is the call's status. A frame of its own (KT13).
#[inline(never)]
fn thread_named(cx: &Ctx, ans: &mut Answer, h: u64) -> Result<(Tid, u64), Status> {
    if h == 0 {
        return Ok((thread::current(), cx.pid));
    }
    let found = {
        let _pin = klock::kdomain::pin();
        let v = View::new(cx.shared, cx.timers, ans);
        hot::thread_of(&v, cx.ht, Handle(h), Rights::MANAGE)?
    };
    let (pid, tid) = found;
    let tid = tid.ok_or(Status::BadState)?;
    // (live: its part is in its record, of that process, and has not ended; kernel threads have none)
    if ksys::part::with_part(&thread::KERNEL_PARTS, tid, |p| p.pid() == pid) == Some(true) {
        Ok((tid, pid))
    } else {
        Err(Status::BadState)
    }
}

/// SUSPENDED and STOPPED_AT_USER raised or lowered on the thread's object, in one take of its lock, its observers' wakes made after (the full path's
/// `ipc::thread_set_stop`).
#[inline(never)]
fn set_stop_hot(
    cx: &Ctx,
    ans: &mut Answer,
    obj: kcore::object::ObjId,
    words: kcore::suspend::Words,
) {
    // (made inside the target's `THREAD` hold: nothing that needs the full path may be in the answer, which a signal change adds none of)
    debug_assert!(!ans.needs_full_after(), "a full-path answer under THREAD");
    {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::thread_set_stop(&mut v, obj, words);
    }
    deliver(cx, ans, false);
}

/// The three thread calls (a frame of its own, KT13: `run`'s is over its limit with each arm).
#[inline(never)]
fn thread_hot(cx: &mut Ctx, ans: &mut Answer, n: usize, a: [u64; 6]) -> Out {
    match n {
        nr::THREAD_SUSPEND => thread_suspend_hot(cx, ans, a),
        nr::THREAD_RESUME => thread_resume_hot(cx, ans, a),
        nr::THREAD_INTERRUPT => thread_interrupt_hot(cx, ans, a),
        _ => Out::Fallback,
    }
}

/// `thread_suspend(thread)` with no object lock (TTB3): the target's own `THREAD` for the count, the thread object's own lock for SUSPENDED, then the
/// process's attention word moves and the harts that run a thread of it are kicked (KSC2).
#[inline(never)]
fn thread_suspend_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let (tid, pid) = match thread_named(cx, ans, a[0]) {
        Ok(t) => t,
        Err(e) => return Out::Done(fail(e)),
    };
    let at_user = match ksys::suspend_flags(a[1]) {
        Ok(f) => f,
        Err(e) => return Out::Done(fail(e)),
    };
    let r = ksys::part_suspend(
        &thread::KERNEL_PARTS,
        tid,
        pid,
        at_user,
        &mut |obj, words| set_stop_hot(cx, ans, obj, words),
    );
    match r {
        Err(e) => Out::Done(fail(e)),
        Ok(parked) => {
            // (KSC2: the suspend's marks are made; the word of the thread's process moves, and the harts that run a thread of it are kicked)
            if let Some(sp) = super::proc_space(pid) {
                crate::smp::raise_attention(sp.attention(), pid, true, || ());
            }
            if !parked && !at_user {
                // (OLF4: the target raises SUSPENDED itself at its stop point; one blocked in a call is woken to reach it. SGN1: not for `AT_USER`)
                super::wake::wake_id(tid);
            }
            Out::Done(Ok((None, None)))
        }
    }
}

/// `thread_resume(thread)` with no object lock: the count goes down under the target's `THREAD`; at 0 SUSPENDED falls in the object's own lock and a parked
/// thread is woken, both after `THREAD` is let go.
#[inline(never)]
fn thread_resume_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let (tid, pid) = match thread_named(cx, ans, a[0]) {
        Ok(t) => t,
        Err(e) => return Out::Done(fail(e)),
    };
    let at_user = match ksys::suspend_flags(a[1]) {
        Ok(f) => f,
        Err(e) => return Out::Done(fail(e)),
    };
    let r = ksys::part_resume(
        &thread::KERNEL_PARTS,
        tid,
        pid,
        at_user,
        &mut |obj, words| set_stop_hot(cx, ans, obj, words),
    );
    match r {
        Err(e) => Out::Done(fail(e)),
        Ok(kcore::suspend::Resumed::Still) => Out::Done(Ok((None, None))),
        Ok(kcore::suspend::Resumed::Running { wake, .. }) => {
            if wake {
                super::wake::wake_id(tid);
            }
            Out::Done(Ok((None, None)))
        }
    }
}

/// `thread_interrupt(thread)` with no object lock: the target's own flag is stored, then the thread is woken by id (PK1: the sleeper prepared its park before it
/// looked at the flag, so it sees the flag or is woken).
#[inline(never)]
fn thread_interrupt_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let (tid, _) = match thread_named(cx, ans, a[0]) {
        Ok(t) => t,
        Err(e) => return Out::Done(fail(e)),
    };
    if thread::interrupt_thread(tid) {
        Out::Done(Ok((None, None)))
    } else {
        Out::Done(fail(Status::BadState))
    }
}

/// `object_wait(h, mask, deadline)`: the checks of the full path (the handle and WAIT, then the mask), then the stored word looked at, the wait
/// registered (the predicate looked at again under the object's lock, PK1), the sleep with no lock, the registration forgotten; the report as
/// `ksys::object_wait_report` makes it (TIMED_OUT, the signals; INTERRUPTED is the full path's).
#[inline(never)]
fn object_wait_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6], bytes: bool) -> Out {
    let h = Handle(a[0]);
    let entry = {
        let _pin = klock::kdomain::pin();
        ipc::resolve_entry(cx.ht, h, Rights::WAIT)
    };
    let obj = match entry {
        Ok(e) => e.obj,
        // (BAD_HANDLE may be a sibling's refused write that has the handle out for a moment: the full path looks again under `HT`)
        Err(Status::BadHandle) => return Out::Fallback,
        Err(e) => return Out::Done(fail(e)),
    };
    if a[1] > u64::from(u32::MAX) || a[1] == 0 || (a[1] as u32) & !abi::signals::WAITABLE != 0 {
        return Out::Done(fail(Status::InvalidArgs));
    }
    let (mask, deadline) = (a[1] as u32, a[2]);
    // (D32: the count, READ as well as WAIT, and that the object is a stream socket end, as the full path checks them)
    let min = if bytes {
        match count_checks(cx, ans, h, obj, (mask, a[3], a[4])) {
            Ok(n) => n,
            // (closed under the call by a sibling, or out of the table in a sibling's write: the full path says which)
            Err(None | Some(Status::BadHandle)) => return Out::Fallback,
            Err(Some(e)) => return Out::Done(fail(e)),
        }
    } else {
        0
    };
    // (IOMMU-SPEC 8.5: the first wait on a vector moves it to this hart, with no lock held, as the full path does. Only for an interrupt object: the
    // request is one look at the object and a compare-and-swap, and while any vector of the machine is unplaced every other wait would pay it (OSP4 part 3,
    // the pairs' boot); the device worker makes the placement, ODV2)
    if crate::aia::vectors_unplaced() {
        if let Some(v) = interrupt_vector(cx, ans, obj) {
            crate::iommu::request_placement(v);
        }
    }
    let rec = if deadline != 0 {
        match thread::obs_rec(thread::current()) {
            Some(r) => Some(r),
            None => {
                debug_assert!(false, "a user thread has a wait record");
                return Out::Fallback;
            }
        }
    } else {
        None
    };
    object_wait_loop(cx, ans, (h, mask, deadline, min), rec)
}

/// The checks `object_wait_bytes` adds to `object_wait`'s (a frame of its own: KT13): READ as well as WAIT (ACCESS_DENIED), the count (INVALID_ARGS), a stream socket end
/// (WRONG_TYPE). `Err(None)`: the object is gone, which the full path answers (BAD_HANDLE).
#[inline(never)]
fn count_checks(
    cx: &Ctx,
    ans: &mut Answer,
    h: Handle,
    obj: kcore::object::ObjId,
    (mask, bytes, flags): (u32, u64, u64),
) -> Result<u64, Option<Status>> {
    {
        let _pin = klock::kdomain::pin();
        ipc::resolve_entry(cx.ht, h, Rights::READ).map_err(Some)?;
    }
    let min = match u32::try_from(bytes) {
        Ok(n)
            if n != 0
                && mask & abi::signals::READABLE != 0
                && flags & !abi::wait_flags::ALL == 0 =>
        {
            u64::from(n)
                | if flags & abi::wait_flags::CAPPED != 0 {
                    kcore::object::CAPPED
                } else {
                    0
                }
        }
        _ => return Err(Some(Status::InvalidArgs)),
    };
    match is_socket(cx, ans, obj) {
        Some(true) => Ok(min),
        Some(false) => Err(Some(Status::WrongType)),
        None => Err(None),
    }
}

/// Is `obj` a stream socket end, in one pin (a wait with a byte count, D32)? `None`: it is gone (the caller takes the full path, which says BAD_HANDLE).
#[inline(never)]
fn is_socket(cx: &Ctx, ans: &mut Answer, obj: kcore::object::ObjId) -> Option<bool> {
    let _pin = klock::kdomain::pin();
    let v = View::new(cx.shared, cx.timers, ans);
    ipc::is_socket_in(&v, obj)
}

/// The vector route of `obj` when it is a live interrupt object routed by a vector (its look under its own lock, in one pin).
#[inline(never)]
fn interrupt_vector(
    cx: &Ctx,
    ans: &mut Answer,
    obj: kcore::object::ObjId,
) -> Option<ipc::VectorRef> {
    let _pin = klock::kdomain::pin();
    let v = View::new(cx.shared, cx.timers, ans);
    ipc::interrupt_vector_in(&v, obj)
}

/// The looks, registrations and sleeps of a hot `object_wait` (a frame of its own, KT13).
#[inline(never)]
fn object_wait_loop(
    cx: &mut Ctx,
    ans: &mut Answer,
    (h, mask, deadline, min): (Handle, u32, u64, u64),
    rec: Option<u32>,
) -> Out {
    // (registrations that found the predicate true while the derived word said it was not: the stored word ahead of the state, a full-path mutation
    // between its change and its settle on another hart. A few: look again; more: the full path, which backs off, rather than a spin here)
    let mut met_runs = 0u32;
    loop {
        // (the handle stopped naming anything live while the call ran: the full path reports what `signals_of` says)
        let Some(seen) = signals_of(cx, ans, h, min) else {
            return Out::Fallback;
        };
        if seen & mask != 0 {
            return Out::Done(Ok((Some(u64::from(seen)), None)));
        }
        let Some(rec) = rec else {
            return Out::Done(Err((Status::TimedOut, Some(u64::from(seen)), None)));
        };
        if thread::now_ns() >= deadline {
            if thread::interrupt_pending_own() {
                return Out::Fallback;
            }
            return Out::Done(Err((Status::TimedOut, Some(u64::from(seen)), None)));
        }
        let kind = if min == 0 {
            ObsKind::Mask(mask)
        } else {
            ObsKind::Count(mask, min)
        };
        match register(cx, ans, h, rec, kind) {
            Ok(true) => {
                let disturbed = sleep_registered(cx, ans, rec, deadline);
                // (OLF5: off every list now, so a match that came at all has written its word; it decides, whatever else woke the thread too and
                // whatever has become of the signal and the handle since)
                if let Some(word) = cx.shared.obs_take_matched(rec) {
                    return Out::Done(Ok((Some(u64::from(word)), None)));
                }
                if disturbed {
                    return Out::Fallback;
                }
            }
            Ok(false) => {
                met_runs = met_runs.saturating_add(1);
                if met_runs > 2 {
                    return Out::Fallback;
                }
            }
            Err(_) => return Out::Fallback,
        }
    }
}

/// One round of a poll's records written to `buf` (`ksys::write_records`), under the caller's space and the memory locks. A frame of its own (KT13).
#[inline(never)]
fn copy_records(cx: &Ctx, buf: u64, items: &[ipc::PortItem], rec: usize) -> Result<(), Status> {
    let _as = cx.aspace.lock();
    let mut mem = crate::vmofam::Session::local();
    let r = ksys::write_records(items, rec, &mut |at, bytes| {
        let to = buf.wrapping_add(at as u64);
        kcore::usercopy::copy_to_user_in(cx.aspace.held_mut(), &mut mem, to, bytes)
    });
    drop(mem);
    r
}

/// Is `len` bytes at `buf` writable (checked before a poll takes anything, as the full path does: INVALID_ARGS there)?
fn writable(cx: &Ctx, buf: u64, len: usize) -> bool {
    let _as = cx.aspace.lock();
    let mut mem = crate::vmofam::Session::local();
    let r = kcore::usercopy::verify_writable_in(cx.aspace.held_mut(), &mut mem, buf, len);
    drop(mem);
    r.is_ok()
}

/// One poll of the port `h` names, in rounds (`hot::poll_rounds`): each round's records taken under `PORTQ` in one pin, copied after it (put back on a
/// failed copy, which the second value says of the first round: a later round's failure ends the poll with the count delivered).
#[inline(never)]
fn poll_once(
    cx: &Ctx,
    ans: &mut Answer,
    (h, buf): (Handle, u64),
    (cap, rec_size, user_ok): (usize, usize, bool),
) -> (Result<usize, HotError>, bool) {
    let mut copy_failed = false;
    let got = hot::poll_rounds(cap, |done, want, round| {
        let to = (h, buf.wrapping_add(done.wrapping_mul(rec_size) as u64));
        let shape = (want, rec_size, user_ok);
        poll_round(cx, ans, to, shape, (round, &mut copy_failed))
    });
    (got, copy_failed)
}

/// One round of [`poll_once`] (a frame of its own: KT13).
#[inline(never)]
fn poll_round(
    cx: &Ctx,
    ans: &mut Answer,
    (h, buf): (Handle, u64),
    (cap, rec_size, user_ok): (usize, usize, bool),
    (round, copy_failed): (&mut hot::PollRound, &mut bool),
) -> Result<usize, HotError> {
    // (the section ends where the copy begins: no copy in a pin)
    let mut pin = Some(klock::kdomain::pin());
    let mut v = View::new(cx.shared, cx.timers, ans);
    let mut jobs = kmem::lazy_jobs();
    hot::port_poll(
        &mut v,
        cx.ht,
        h,
        (cap, user_ok),
        round,
        &mut jobs as &mut dyn kcore::job::JobsAt,
        |items, _| {
            drop(pin.take());
            let r = copy_records(cx, buf, items, rec_size);
            *copy_failed = r.is_err();
            // (a new section for the commit or the put-back, which reach the port's slot again by its id)
            pin = Some(klock::kdomain::pin());
            r
        },
        ipc::as_ledger,
    )
}

/// The port `h` names, when the caller may wait on it (IPF2: its concurrency limit and the caller's association are by the port's identity).
#[inline(never)]
fn port_named(cx: &Ctx, h: Handle) -> Option<kcore::object::ObjId> {
    let _pin = klock::kdomain::pin();
    let e = cx.ht.get(h).ok()?;
    e.rights.contains(Rights::WAIT).then_some(e.obj)
}

/// "Associated until its next wait on that port" (IPF2): a thread that waits on the port it is associated with leaves it first.
#[inline(never)]
fn leave_port(cx: &Ctx, ans: &mut Answer, port: kcore::object::ObjId) {
    let assoc = thread::current_port_assoc();
    if assoc.port() != Some(port) {
        return;
    }
    // (no rule and so no wake: the caller asks to take next, `poll_admitted`)
    let _pin = klock::kdomain::pin();
    View::new(cx.shared, cx.timers, ans).port_leave(assoc);
}

/// One poll under the port's concurrency limit (IPF2): a unit of its count taken first (a `granted` caller, woken by the port, has one), the poll,
/// then the unit kept with the association or given back, and the port's rule. At the limit nothing is polled.
#[inline(never)]
fn poll_admitted(
    cx: &Ctx,
    ans: &mut Answer,
    (port, granted): (Option<kcore::object::ObjId>, bool),
    to: (Handle, u64),
    shape: (usize, usize, bool),
) -> (Result<usize, HotError>, bool) {
    let Some(port) = port else {
        return poll_once(cx, ans, to, shape);
    };
    let admitted = {
        let _pin = klock::kdomain::pin();
        View::new(cx.shared, cx.timers, ans).port_admit(port, granted, thread::current_port_assoc())
    };
    let r = if admitted {
        poll_once(cx, ans, to, shape)
    } else {
        (Ok(0), false)
    };
    let took = matches!(r.0, Ok(n) if n > 0);
    finish_port(cx, ans, port, (granted, admitted, took));
    r
}

/// The end of a take, or of a grant that will not be used (`View::port_finish`).
#[inline(never)]
fn finish_port(
    cx: &Ctx,
    ans: &mut Answer,
    port: kcore::object::ObjId,
    (granted, admitted, took): (bool, bool, bool),
) {
    let _pin = klock::kdomain::pin();
    View::new(cx.shared, cx.timers, ans).port_finish(
        port,
        thread::current_port_assoc(),
        granted,
        admitted,
        took,
    );
}

/// `port_wait_many(port, buf, capacity, deadline, record_size)`: the checks, the buffer verified, then polls (taken under `PORTQ`, copied after it, put
/// back on a failed copy) and, while nothing is ready or the port's limit leaves no room, sleeps as one of the port's waiters (PW).
#[inline(never)]
fn port_wait_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let (h, buf, cap, deadline, rec_size) = match ksys::port_wait_many_check(a) {
        Ok(x) => x,
        Err(e) => return Out::Done(fail(e)),
    };
    if !writable(cx, buf, cap.saturating_mul(rec_size)) {
        return Out::Fallback;
    }
    // (one look for the whole call, so that the admission and the polls agree. No port named: not one, or out of the table in a sibling's refused write:
    // the full path looks again under `HT` and says which)
    let Some(port) = port_named(cx, h) else {
        return Out::Fallback;
    };
    port_wait_loop(cx, ans, port, (h, buf, cap, deadline, rec_size))
}

/// What a refused poll answers. BAD_HANDLE may be a sibling's refused write that has the handle out for a moment: the full path looks again under `HT`. (A
/// frame of its own: KT13.)
#[inline(never)]
fn poll_failed(e: HotError) -> Out {
    match e {
        HotError::Status(Status::BadHandle) => Out::Fallback,
        e => reply_of(Err(e)),
    }
}

/// The polls and sleeps of a hot `port_wait_many` (a frame of its own, KT13).
#[inline(never)]
fn port_wait_loop(
    cx: &mut Ctx,
    ans: &mut Answer,
    named: kcore::object::ObjId,
    (h, buf, cap, deadline, rec_size): (Handle, u64, usize, u64, usize),
) -> Out {
    let user_ok = rec_size >= abi::limits::PORT_PACKET_BYTES;
    leave_port(cx, ans, named);
    let port = Some(named);
    // (woken by the port: its rule reserved a unit and counts the caller among the woken until it polls)
    let mut granted = false;
    loop {
        let (got, copy_failed) = poll_admitted(
            cx,
            ans,
            (port, core::mem::take(&mut granted)),
            (h, buf),
            (cap, rec_size, user_ok),
        );
        deliver(cx, ans, false);
        match got {
            Ok(0) => {}
            Ok(n) => return Out::Done(Ok((Some(n as u64), None))),
            Err(_) if copy_failed => return Out::Fallback,
            Err(HotError::Full(_)) => return Out::Fallback,
            Err(e) => return poll_failed(e),
        }
        if deadline == 0 || thread::now_ns() >= deadline {
            if deadline != 0 && thread::interrupt_pending_own() {
                return Out::Fallback;
            }
            return Out::Done(fail(Status::TimedOut));
        }
        let Some(rec) = thread::obs_rec(thread::current()) else {
            debug_assert!(false, "a user thread has a wait record");
            return Out::Fallback;
        };
        match poller_sleep(cx, ans, (h, port), rec, deadline) {
            Some(g) => granted = g,
            None => return Out::Fallback,
        }
    }
}

/// One sleep of a waiter of the port `h` names: filed under the port's lock (PK1) by the thread's effective priority, the wakes the port's rule made
/// delivered, asleep with no lock. Whether the port woke it (a grant, which the next poll uses). `None`: the full path (the registration found no
/// room or the handle gone, or the sleep ended for a mark or an interrupt; nothing is left registered and a grant was given back).
#[inline(never)]
fn poller_sleep(
    cx: &mut Ctx,
    ans: &mut Answer,
    (h, port): (Handle, Option<kcore::object::ObjId>),
    rec: u32,
    deadline: u64,
) -> Option<bool> {
    let me = thread::current();
    let reg = {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        hot::port_wait_register(&mut v, cx.ht, h, rec, || {
            thread::effective_priority_of(me).unwrap_or(0)
        })
    };
    match reg {
        Ok(true) => {
            // (before the sleep: the rule that ran with the filing may have woken another waiter, or this one)
            deliver(cx, ans, false);
            sleep_unlisted(cx, ans, rec, deadline);
            let granted = {
                let _pin = klock::kdomain::pin();
                View::new(cx.shared, cx.timers, ans)
                    .port_waiter_leave(rec, thread::current_port_assoc())
            };
            if cx.disturbed() {
                if let (true, Some(p)) = (granted, port) {
                    finish_port(cx, ans, p, (true, true, false));
                    deliver(cx, ans, false);
                }
                return None;
            }
            Some(granted)
        }
        Ok(false) => Some(false),
        Err(_) => None,
    }
}

/// A `channel_call` record, read and checked as `ksys` reads it (the sizes).
struct CallRec {
    req_bytes: u64,
    req_handles: u64,
    nbytes: usize,
    nhandles: usize,
    call: ksys::Call,
}

/// The record at `a[1]` (`None`: a bad pointer or a size the full path reports).
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: the record is CHANNEL_CALL_ARGS_BYTES (56) long, every offset read is below it
fn call_record(cx: &mut Ctx, a: [u64; 6]) -> Option<CallRec> {
    let rec = stage(cx, a[1], abi::CHANNEL_CALL_ARGS_BYTES)?;
    if rec.len() < abi::CHANNEL_CALL_ARGS_BYTES {
        return None;
    }
    let le64 = |at: usize| u64::from_le_bytes(rec[at..at + 8].try_into().unwrap_or([0; 8]));
    let le32 = |at: usize| u32::from_le_bytes(rec[at..at + 4].try_into().unwrap_or([0; 4]));
    let (nbytes, nhandles) = (le32(16) as usize, le32(20) as usize);
    // (a deadline of 0 is INVALID_ARGS, which the full path reports, IPK5)
    if nbytes > MAX_MSG_BYTES || nhandles > MAX_MSG_HANDLES || le64(48) == 0 {
        return None;
    }
    Some(CallRec {
        req_bytes: le64(0),
        req_handles: le64(8),
        nbytes,
        nhandles,
        call: ksys::Call::new(
            (Handle(a[0]), kcore::object::ObjId::NONE, 0),
            (le64(24), le64(32)),
            (
                (le32(40) as usize).min(MAX_MSG_BYTES),
                (le32(44) as usize).min(MAX_MSG_HANDLES),
            ),
            (le64(48), None),
        ),
    })
}

/// `channel_call(ch, record)` with no `OBJ0`: the record and the request staged; the call entered in the donation graph (DC1); the request queued and the
/// reply's wait registered in one take of the pair's locks (`hot::channel_call`, PK1); the servers woken onto this hart (L24); the sleep with no lock;
/// the reply read as a hot read. Before the request is queued every failure is a fallback; after it, the call's end is the full path's reply half
/// ([`Out::CallCold`]) whenever the hot one cannot finish it as the full path would.
#[inline(never)]
fn channel_call_hot(cx: &mut Ctx, ans: &mut Answer, a: [u64; 6]) -> Out {
    let Some(r) = call_record(cx, a) else {
        return Out::Fallback;
    };
    // (an interrupt already pending ends the call before anything is sent: the full path takes the flag)
    if r.call.deadline != 0 && thread::interrupt_pending_own() {
        return Out::Fallback;
    }
    let Some(rec) = thread::obs_rec(thread::current()) else {
        debug_assert!(false, "a user thread has a wait record");
        return Out::Fallback;
    };
    if !call_handle_ok(cx, r.call.ch) {
        return Out::Fallback;
    }
    let Some(data) = stage(cx, r.req_bytes, r.nbytes) else {
        return Out::Fallback;
    };
    let Some(handles) = stage_handles(cx, r.req_handles, r.nhandles) else {
        return Out::Fallback;
    };
    call_send_wait(cx, ans, &r.call, (data, handles), rec)
}

/// Does `ch` carry READ and WRITE (else the full path says WRONG_TYPE or ACCESS_DENIED, in its order)?
#[inline(never)]
fn call_handle_ok(cx: &Ctx, ch: Handle) -> bool {
    let _pin = klock::kdomain::pin();
    cx.ht
        .get(ch)
        .is_ok_and(|e| e.rights.contains(Rights::READ) && e.rights.contains(Rights::WRITE))
}

/// A hot `channel_call` past its checks and staging: the call begun (DC1), the request sent, the reply waited for (a frame of its own, KT13).
#[inline(never)]
fn call_send_wait(
    cx: &mut Ctx,
    ans: &mut Answer,
    c: &ksys::Call,
    (data, handles): (Vec<u8>, Vec<Handle>),
    rec: u32,
) -> Out {
    let me = thread::current();
    // (a3 of a call that was not kept is 0, whatever the caller left in it: CALL3)
    cx.a3 = Some(0);
    // (the box that keeps the held slots is made before anything is sent; none: the full path, with nothing changed)
    let Ok(room) = ksys::HeldSlots::room(handles.len()) else {
        return Out::Fallback;
    };
    // (DC1: the call is this thread's in the donation graph before a reader can take its request; its number is the thread's own next, CALL2)
    let call = thread::pi_call_begin(me);
    let sent = send_call(cx, ans, (c.ch, data, &handles), (me as u64, call), rec);
    // (the slots of the handles the request carried stay held for a withdraw, until the call ends or is parked: `release_held`)
    let held = if sent.is_ok() {
        ksys::HeldSlots::fill(room, handles)
    } else {
        None
    };
    // (the request is queued and this thread blocks next: the server it woke runs on this hart, L24)
    deliver(cx, ans, sent.is_ok());
    let (id, registered, end) = match sent {
        Ok(x) => x,
        Err(e) => {
            thread::pi_call_end(me);
            return reply_of(Err(e));
        }
    };
    call_awaited(cx, ans, (c, me, rec), ((id, end, registered), held))
}

/// The reply of a hot call whose request was sent, waited for, and the call's end if it is not the full path's (a frame of its own, KT13).
#[inline(never)]
fn call_awaited(
    cx: &mut Ctx,
    ans: &mut Answer,
    (c, me, rec): (&ksys::Call, Tid, u32),
    ((id, end, registered), held): (
        (u64, kcore::object::ObjId, bool),
        Option<kcore::fbox::FBox<ksys::HeldSlots>>,
    ),
) -> Out {
    let mut made = ksys::Call::new(
        (c.ch, end, id),
        (c.rd_bytes, c.rd_handles),
        (c.max_bytes(), c.max_handles()),
        (c.deadline, held),
    );
    let out = call_wait_reply(cx, ans, rec, &mut made, registered);
    if !matches!(out, Out::CallCold(_)) {
        // (the call is over: its record leaves the caller's end, with the wait's registration and a reply no read took, CALL2)
        // (HR2: a read whose own end was finished on the full path left the answer with no buffers, and its payment may have let another thread take
        // the hart's. Ending the record releases the handles of a reply no read took, which cannot be refused: room for the releases alone, a frame
        // at most. Whatever takes handles refits first, refusably, and nothing else after `finish_full` releases without that)
        if !ans.has_bufs() {
            take_bufs_back(ans);
            // (refused only when the emergency reserve has none: a debug panic at a release, up to `MAX_MSG_HANDLES` references leaked in release)
            let _ = crate::heap::nofail(|| ans.fit_releases());
            thread::note_hot_bufs(|| ans.has_bufs());
        }
        call_record_end(cx, ans, &made);
        call_end(me);
    }
    out
}

/// A hot call's record out of the caller's end (`ipc::call_end`), in a pin, what it freed released after (`deliver`). A frame of its own (KT13).
#[inline(never)]
fn call_record_end(cx: &mut Ctx, ans: &mut Answer, call: &ksys::Call) {
    {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(cx.shared, cx.timers, ans);
        ipc::call_end(&mut v, call.end, call.id, &mut kmem::lazy_jobs());
    }
    deliver(cx, ans, false);
    // (the call can no longer be withdrawn: the slots its request held are freed, under the caller's `HT` alone; nothing for a call with no handles)
    if !call.held().is_empty() {
        cx.ht.with_table_mut(|t| {
            for &h in call.held() {
                t.release_held(h);
            }
        });
    }
}

/// The request queued and the reply's wait registered, under the caller's `HT` in one pin (a frame of its own, KT13).
#[inline(never)]
fn send_call(
    cx: &Ctx,
    ans: &mut Answer,
    (ch, data, handles): (Handle, Vec<u8>, &[Handle]),
    caller: (u64, u64),
    wait: u32,
) -> Result<(u64, bool, kcore::object::ObjId), HotError> {
    // (the room for the handles' entries before `HT`, review n9; none: the full path, with nothing sent)
    let room = hot::WriteRoom::new(handles.len())
        .map_err(|_| HotError::Full(kcore::ipc::Full::NotObserving))?;
    let mut g = cx.ht.lock();
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    hot::channel_call(
        &mut v,
        &mut g,
        ch,
        (data, room),
        handles,
        &mut kmem::lazy_jobs(),
        caller,
        wait,
    )
}

/// The end of a `channel_call` (both ends): a server the request woke for a hand-off that is still queued here is offered to the other harts (the caller
/// did not block after all), and the call leaves the donation graph (DC1).
fn call_end(me: Tid) {
    thread::push_owed();
    thread::pi_call_end(me);
}

/// The wait for a hot `channel_call`'s reply and its read (a frame of its own, KT13). `registered`: the enqueue's take registered the wait.
#[inline(never)]
fn call_wait_reply(
    cx: &mut Ctx,
    ans: &mut Answer,
    rec: u32,
    call: &mut ksys::Call,
    mut registered: bool,
) -> Out {
    // (the full path takes the call over with its slots to free: `Call::handed`)
    let cold = |call: &mut ksys::Call| Out::CallCold(call.handed());
    loop {
        if registered && sleep_registered(cx, ans, rec, call.deadline) {
            return cold(call);
        }
        // (a reply's take may need the room for its handles' notes: made if the hart had none spare. Refused, the full path's reply half takes the
        // reply or keeps the call, WN6; no wait for memory)
        if ans.refit().is_err() {
            return cold(call);
        }
        thread::note_hot_bufs(|| ans.has_bufs());
        let mut fallback = false;
        let r = read_message(
            cx,
            ans,
            (call.ch, call.id),
            (call.rd_bytes, call.rd_handles),
            (call.max_bytes(), call.max_handles()),
            &mut fallback,
            // (a reply is read here, not a request: it lends nothing, L22)
            (false, &mut |_| {}),
        );
        deliver(cx, ans, false);
        // (the registration said the reply was there (or the peer gone) and the read found nothing to take: another read holds the only reply while the
        // peer is closed. Looking again at once would spin here with no window to the deadline (OSP4 part 3, review M1): `hot::reply_step` sends it to
        // the full path's reply half, which waits with its back-off)
        match r {
            Ok(x) => return Out::Done(Ok(x)),
            Err(e) => match hot::reply_step(&e, fallback, registered) {
                hot::ReplyStep::Cold => return cold(call),
                hot::ReplyStep::Again => {}
                hot::ReplyStep::Report => return reply_of(Err(e)),
            },
        }
        if thread::now_ns() >= call.deadline {
            // (a timeout takes the request back if the server has not read it, and the handles with it: the full path has the handle table, IPK5)
            return cold(call);
        }
        let reg = {
            let _pin = klock::kdomain::pin();
            let mut v = View::new(cx.shared, cx.timers, ans);
            hot::wait_register(&mut v, cx.ht, call.ch, rec, ObsKind::Call(call.id))
        };
        registered = match reg {
            Ok(r) => r,
            Err(_) => return cold(call),
        };
    }
}

/// The end of a hot `channel_call` that the full path takes over after its request was queued: its reply half (the wait, the read, INTERRUPTED and
/// TIMED_OUT as it reports them, a pager's page waited for), the cleanup a call's end makes, and the wakes of what it destroyed.
#[cold]
#[inline(never)]
fn call_cold(call: &ksys::Call) -> Reply {
    // (WN6: the wait runs on the thread's own section, which nothing can refuse; `waits::call_reply` leaves it for a full one only to take a reply,
    // and keeps the call if there is none to be had)
    let r = if let Some(mut cx) = super::call::CallCx::own() {
        let r = super::waits::call_reply(&mut cx, call);
        // (the call is over, whichever way: its record leaves the caller's end, CALL2; or it is kept, parked, for a resume, CALL3)
        super::waits::call_finish(&mut cx, call);
        super::call::call_end(cx);
        r
    } else {
        // (not reached: a user thread is made with its section, and a hot call holds none. No memory is waited for: the call ends, its record
        // leaving the caller's end over the hart's own answer, as the hot path's end does, and the slots its request held go with the table's
        // teardown)
        debug_assert!(false, "a user thread in a call has its own section");
        end_without_cx(call);
        notify();
        fail(Status::BadState)
    };
    call_end(thread::current());
    r
}

/// A call's record out of the caller's end with no call context (`call_cold`'s last resort), over this hart's own answer: what it freed is released as
/// `finish_without_cx` does. No memory for the answer: the record stays until its end is destroyed (the end's destruction frees it).
#[cold]
#[inline(never)]
fn end_without_cx(call: &ksys::Call) {
    let (Some(shared), Some(timers)) = (obj_shared(), hot_timers()) else {
        return;
    };
    let Some(mut ans) = take_answer() else {
        return;
    };
    {
        let _pin = klock::kdomain::pin();
        let mut v = View::new(shared, timers, &mut ans);
        // (IPK5: as for a killed caller, which takes back a request the server has not read, as with a context: with no table to put the handles back in (it goes with the process) they are released, and the slots held for
        // them are the table's teardown's)
        ipc::call_interrupt(
            &mut v,
            None,
            (call.end, call.id),
            call.held(),
            ipc::Unread::End,
            &mut kmem::lazy_jobs(),
        );
        ipc::call_end(&mut v, call.end, call.id, &mut kmem::lazy_jobs());
    }
    // (not woken yet: the withdraw's signal edges are made with the destructions' wakes)
    finish_without_cx(&mut ans);
    give_answer(ans);
}

/// `handle_close(h)` with no `OBJ0` (OSP5). A memory-pressure level other than NORMAL falls back first (SFU7: the full path's close runs the
/// collector's pressure trigger, `hot::pressure_allows`). Then the close under the caller's `HT` in one pin (`hot::close`: the handle out, its reference dropped, the
/// object destroyed here when nothing of the full path is needed); then, with no lock, the destroyed object's credit applied to its job (the ledger, no lock), a
/// destroyed VMO's store reference released (`vmofam::release_vmo`, as the graveyard's cleanup does), its body dropped, and the wakes made; a close the
/// hot path handed over (`Answer::release`: queued handles, a close watch, a kind whose going is the owner's) is finished on the full path in this
/// call (`deliver`, `finish_full`). BAD_HANDLE is answered here. Then this hart's epoch work (the slots a destruction retired, two epochs on).
#[inline(never)]
fn close_hot(cx: &mut Ctx, ans: &mut Answer, h: Handle) -> Out {
    // (SFU7: at a pressure level other than NORMAL the full path's close runs the collector's pressure trigger, as a creation's does)
    if !hot::pressure_allows(crate::ledger::PRESSURE.level()) {
        return Out::Fallback;
    }
    let r = close_and_free(cx, ans, h);
    deliver(cx, ans, false);
    klock::kdomain::reclaim_slots();
    reply_of(r.map(|()| (None, None)))
}

/// The close of [`close_hot`] and what it leaves done after its locks: the credit, a VMO's store, the body dropped. A frame of its own (KT13: a body
/// is large).
#[inline(never)]
fn close_and_free(cx: &mut Ctx, ans: &mut Answer, h: Handle) -> Result<(), HotError> {
    let mut closed = hot::Closed::default();
    let r = close_locked(cx, ans, h, &mut closed);
    if let Some(credit) = closed.credit {
        ipc::apply_credit(&mut kmem::lazy_jobs(), credit);
    }
    if let Some((id, flags, obj)) = closed.vmo {
        crate::vmofam::release_vmo_object(id, flags, Some(obj));
    }
    // (the body, a queue's messages or a port's slab, is freed with no lock held, as `closed` goes)
    r
}

/// The locked part of [`close_hot`]: the caller's `HT`, one pin, `hot::close` into `closed`. A frame of its own (KT13).
#[inline(never)]
fn close_locked(
    cx: &mut Ctx,
    ans: &mut Answer,
    h: Handle,
    closed: &mut hot::Closed,
) -> Result<(), HotError> {
    let mut g = cx.ht.lock();
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    hot::close(&mut v, &mut g, h, closed)
}

/// What a hot creation makes before its locks besides its room (OSP5): a VMO's store half, a timer's room in the queues.
struct Made {
    /// A `vmo_create`'s VMO and its handle's rights (`ksys::vmo_create_store`), given back if the object is not made.
    vmo: Option<(kcore::aspace::VmoRef, Rights)>,
    /// A `timer_create`'s room in every hart's queue (`TimerSet::reserve`), given back if the timer is not made.
    timer: bool,
}

/// The creating calls with no `OBJ0` (OSP5): `channel_create(job)`, `event_create(job)`, `port_create(job)`, `timer_create(job)` and a non-LARGE
/// `vmo_create(bytes, job, flags)`. In order: a memory-pressure level other than NORMAL falls back (SFU7: the full path's creation asks for a pass);
/// a VMO's arguments are looked at (any refusal falls back: the full path reports it first); the payer (`hot_payer`: 0 the caller's own job, read
/// from its process's header with no lock; a job handle resolved under the caller's `HT`, its BAD_HANDLE, WRONG_TYPE and ACCESS_DENIED answered here;
/// the policy's admission and a use of the job held to the end of the call, `payer_take`/`payer_give`, a refusal of which falls back); then everything allocated **before any lock** (the slots, the queues or the
/// slab, a timer's room in the queues and its hart, a VMO's store half in a memory session of its own); then the creation under the caller's `HT` in
/// one pin (`hot::*_create`: a refusal is `Full` with nothing changed, and what was made before the locks is given back); then the wakes and this
/// hart's epoch work.
#[inline(never)]
fn create_hot(cx: &mut Ctx, ans: &mut Answer, n: usize, a: [u64; 6]) -> Out {
    if !hot::pressure_allows(crate::ledger::PRESSURE.level()) {
        return Out::Fallback;
    }
    if n == nr::PORT_CREATE {
        if let Err(e) = ipc::port_limit_of(a[1], a[2]) {
            return Out::Done(fail(e));
        }
    }
    let (value, kind) = match n {
        nr::CHANNEL_CREATE => (a[0], abi::deny::CHANNEL),
        nr::EVENT_CREATE => (a[0], abi::deny::EVENT),
        nr::PORT_CREATE => (a[0], abi::deny::PORT),
        nr::TIMER_CREATE => (a[0], abi::deny::TIMER),
        _ if ksys::vmo_create_hot_args(&a) => (a[1], abi::deny::VMO),
        _ => return Out::Fallback,
    };
    let payer = match hot_payer(cx, value, kind) {
        Ok(Some(p)) => p,
        Ok(None) => return Out::Fallback,
        Err(s) => return Out::Done(fail(s)),
    };
    let made = create_made(cx, ans, n, &a, payer);
    // (the use of the job `hot_payer` took, given back on every path: the charge, if any, was made while it was held)
    hot::payer_give(&mut kmem::lazy_jobs(), payer);
    let Some(r) = made else {
        return Out::Fallback;
    };
    deliver(cx, ans, false);
    klock::kdomain::reclaim_slots();
    reply_of(r)
}

/// The room of [`create_hot`] and what else it makes before its locks, the creation, and what a refusal gives back (the slots go back when the room
/// is dropped). `None`: nothing could be made (the full path makes the call). A frame of its own (KT13).
#[inline(never)]
fn create_made(
    cx: &mut Ctx,
    ans: &mut Answer,
    n: usize,
    a: &[u64; 6],
    payer: kcore::job::Payer,
) -> Option<NewHandles> {
    let mut room = room_for(cx, n, a)?;
    // (the room's unused slots go back as it goes)
    create_in(cx, ans, (n, a), payer, &mut room)
}

/// [`create_made`] with its room: what else is made before the locks, the creation, and what a refusal gives back. A frame of its own (KT13).
#[inline(never)]
fn create_in(
    cx: &mut Ctx,
    ans: &mut Answer,
    (n, a): (usize, &[u64; 6]),
    payer: kcore::job::Payer,
    room: &mut hot::CreateRoom<'static>,
) -> Option<NewHandles> {
    let made = make_more(cx, n, a, payer)?;
    let r = create_locked(cx, ans, n, room, made.vmo, payer);
    if r.is_err() {
        unmake(cx, &made);
    }
    Some(r)
}

/// The handles' numbers a creation answers (one, or a channel's two), or its refusal.
type NewHandles = Result<(Option<u64>, Option<u64>), HotError>;

/// The room of a creation of syscall `n`'s kind (`None`: the store could not grow, or a queue or slab not made).
#[inline(never)]
fn room_for(cx: &Ctx, n: usize, a: &[u64; 6]) -> Option<hot::CreateRoom<'static>> {
    match n {
        nr::CHANNEL_CREATE => hot::CreateRoom::channel(cx.shared),
        // (the arguments were checked by `create_hot`)
        nr::PORT_CREATE => {
            hot::CreateRoom::port(cx.shared, ipc::port_limit_of(a[1], a[2]).unwrap_or(0))
        }
        _ => hot::CreateRoom::one(cx.shared),
    }
    .ok()
}

/// The locked part of [`create_hot`]: the caller's `HT`, one pin, the kind's `hot::*_create` over the room made before (a timer's home and slack read
/// here, `thread::timer_env`). The new handles' numbers. A frame of its own (KT13).
#[inline(never)]
fn create_locked(
    cx: &mut Ctx,
    ans: &mut Answer,
    n: usize,
    room: &mut hot::CreateRoom<'static>,
    vmo: Option<(kcore::aspace::VmoRef, Rights)>,
    payer: kcore::job::Payer,
) -> Result<(Option<u64>, Option<u64>), HotError> {
    let env = if n == nr::TIMER_CREATE {
        thread::timer_env(nr::TIMER_CREATE)
    } else {
        kcore::timer::Env::default()
    };
    let mut g = cx.ht.lock();
    let _pin = klock::kdomain::pin();
    let mut v = View::new(cx.shared, cx.timers, ans);
    let jobs = &mut kmem::lazy_jobs();
    match (n, vmo) {
        (nr::CHANNEL_CREATE, _) => hot::channel_create(&mut v, &mut g, room, payer, jobs)
            .map(|(x, y)| (Some(x.0), Some(y.0))),
        (nr::EVENT_CREATE, _) => {
            hot::event_create(&mut v, &mut g, room, payer, jobs).map(|h| (Some(h.0), None))
        }
        (nr::PORT_CREATE, _) => {
            hot::port_create(&mut v, &mut g, room, payer, jobs).map(|h| (Some(h.0), None))
        }
        (nr::TIMER_CREATE, _) => {
            hot::timer_create(&mut v, &mut g, room, &env, payer, jobs).map(|h| (Some(h.0), None))
        }
        (_, Some(vmo)) => hot::vmo_object_create(&mut v, &mut g, room, vmo, payer, jobs)
            .map(|h| (Some(h.0), None)),
        _ => Err(HotError::Full(ipc::Full::Refused)),
    }
}

/// The payer of a hot creation (AC4, SYSCALLS.md P5), resolved under the caller's `HT` and held (`hot::payer_take`): `value` 0 is the caller's own
/// job (its process's header, read in a pin with no lock: OSP5 item 3); any other value a job handle with MANAGE, looked up in the caller's table
/// under its lock (`Err`: BAD_HANDLE, WRONG_TYPE or ACCESS_DENIED, the call's answer). Then, in one entry of the ledger's gate (after `HT`), the job's creation
/// policy admits `kind` (`Jobs::admit`) and a use of the job is taken, which [`create_hot`] gives back (`hot::payer_give`) on every path after the
/// creation: so a close of the job's last handle and a `job_create` that reuses its ledger slot cannot move the charge to another job (review of
/// OSP5, finding 1). `Ok(None)`: the full path (no published process, or the policy refused: the full path answers in its order; no use is held).
/// A frame of its own (KT13).
#[inline(never)]
fn hot_payer(cx: &Ctx, value: u64, kind: u64) -> Result<Option<kcore::job::Payer>, Status> {
    let Some(pid) = super::current_pid() else {
        return Ok(None);
    };
    let g = cx.ht.lock();
    let pin = klock::kdomain::pin();
    let Some(own) = super::proc_head(pid, &pin).map(|p| p.job()) else {
        return Ok(None);
    };
    hot::payer_take(
        cx.shared.cells(),
        &g,
        (own, value, kind),
        &mut kmem::lazy_jobs(),
    )
}

/// What a hot creation makes before its locks besides its room (`Made`): a timer's room in every hart's queue, a VMO's store half. `None`: no queues
/// yet, or a VMO's store refused (the full path makes the call and reports). A frame of its own (KT13).
#[inline(never)]
fn make_more(cx: &Ctx, n: usize, a: &[u64; 6], payer: kcore::job::Payer) -> Option<Made> {
    let mut made = Made {
        vmo: None,
        timer: false,
    };
    if n == nr::TIMER_CREATE {
        cx.timers.reserve().ok()?;
        made.timer = true;
    }
    if n == nr::VMO_CREATE {
        made.vmo = Some(vmo_store(a, payer)?);
    }
    Some(made)
}

/// A hot `vmo_create`'s store half, in a memory session of its own before any lock (`ksys::vmo_create_store`). A frame of its own (KT13: a session is
/// large).
#[inline(never)]
fn vmo_store(a: &[u64; 6], payer: kcore::job::Payer) -> Option<(kcore::aspace::VmoRef, Rights)> {
    let mut mem = crate::vmofam::Session::call();
    ksys::vmo_create_store(&mut mem, a, payer).ok()
}

/// What a refused hot creation made before its locks given back (the slots go back when the room is dropped).
#[inline(never)]
fn unmake(cx: &Ctx, made: &Made) {
    if made.timer {
        cx.timers.unreserve();
    }
    if let Some((id, _)) = made.vmo {
        let mut mem = crate::vmofam::Session::call();
        ksys::vmo_create_unmake(&mut mem, id);
    }
}
