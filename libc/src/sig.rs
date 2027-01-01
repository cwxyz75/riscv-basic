//! Signals (S11, OD119; SGN2): a subset delivered *where a program waits or calls the library*, not asynchronously into a running
//! loop. The shell writes one byte (the signal number) to the channel a program holds as `Role::SignalChannel`; the library
//! reads it whenever the program blocks (a stream read or write, `sleep`, `pause`, `sigsuspend`, `waitpid`, `poll`) and on
//! the calls that can unblock one (`raise`, `sigprocmask`, `kill` of itself), runs the handler on the calling thread, and a
//! blocking call a handler interrupted returns `EINTR` (unless the handler was installed with `SA_RESTART`, which restarts
//! `read`, `write` and `waitpid` but never `sleep`, `pause`, `sigsuspend` or `poll`). `alarm` and `setitimer` are deadlines
//! the same waits honour. A default action that ends the program ends it with the exit code `-2000 - signal`, which
//! `waitpid` reports as "killed by that signal"; SIGKILL is the shell ending the process (a program cannot catch it).
//!
//! **A thread that runs** (SGN4): a signal reaches it wherever it is. The sender (`sigsend.rs`) pokes and interrupts it, and the signal thread
//! delivers to one that runs the program's own code.
//!
//! **Faults** (SGN3): a fault's signal is the signal thread's (`sigthread.rs`), which runs the handler on the thread that faulted, on a frame of
//! Linux's layout, wherever it was.
//!
//! **Per thread** (SGN2, in the thread block's `SignalState`): the mask, the set sent to the thread (`raise`, `abort`, `SIGPIPE`), the depth of library
//! entries and the calls kept parked. The process keeps the actions and the set sent to it (`kill`, `alarm`, the shell). A thread takes from both.
//!
//! **Where a handler runs.** Never while the thread holds a library lock (`held`, `crate::sync`): a delivery is then put off to the way out of the
//! outermost entry ([`enter`]), and only what the handlers *would* make of the call (`EINTR` or not) is worked out. Every blocking system call goes
//! through [`block_on`] or one of the waits here, which end as `cfmt::sigwait` says.

use crate::errno;
use crate::setjmp::{DEPTH_WORD, MASK_SAVED_WORD, MASK_WORD, PARKED_WORD};
use core::cell::Cell;
use core::ffi::c_int;
use core::sync::atomic::{compiler_fence, AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use rt::abi::signals as sg;
use rt::abi::status::Status;
use rt::rpc::CallError;
use rt::sys;
use rt::tls::{SignalState, PARKED};

use crate::sigsend::Threads;
use crate::sync::Mutex;
use cfmt::sigwait::{short_of_memory, step, Answer, Call, Ran, Short, Step};

pub type Handler = usize;
pub const SIG_DFL: Handler = 0;
pub const SIG_IGN: Handler = 1;
pub const SIG_ERR: Handler = usize::MAX;

pub const SIGKILL: c_int = 9;
pub const SIGSTOP: c_int = 19;
const SA_NOCLDSTOP: c_int = 1;
const SA_NOCLDWAIT: c_int = 2;
const SA_SIGINFO: c_int = 4;
pub(crate) const SA_RESTART: c_int = 0x1000_0000;
pub(crate) const SA_NODEFER: c_int = 0x4000_0000;
pub(crate) const SA_RESETHAND: c_int = 0x8000_0000u32 as c_int;
pub(crate) const SA_ONSTACK: c_int = 0x0800_0000;
const SS_ONSTACK: c_int = 1;
pub(crate) const SS_DISABLE: c_int = 2;
const MINSIGSTKSZ: usize = 4096;
const SIG_BLOCK: c_int = 0;
const SIG_UNBLOCK: c_int = 1;
const SIG_SETMASK: c_int = 2;
const EINTR: c_int = 4;

/// The exit code of a program ended by the default action of signal `sig`.
pub const SIGNALED_BASE: i32 = -2000;

use crate::ptimer::Timers;
use alloc::sync::Arc;
use alloc::vec::Vec;
use cfmt::sigtab::SigTable as Table;

use crate::fdkinds::SignalSet;

/// The signal table: the actions and the process's pending set. Its lock is one per process, so the delivery check does not take it when there is
/// nothing to deliver: [`PENDING`] is written by whoever changes the table before it lets go.
static TABLE: Signals = Signals(Mutex::new(State {
    table: Table::new(),
    signalfds: Vec::new(),
    threads: Threads::new(),
    timers: Timers::new(),
    rt: cfmt::sigrt::Queue::new(),
}));
/// Whether `SIGCHLD` has a handler: a sleep then listens for children too (`reactor.rs`).
static CHILD_CAUGHT: AtomicBool = AtomicBool::new(false);

/// `SIGCHLD` has a handler.
pub(crate) fn child_caught() -> bool {
    CHILD_CAUGHT.load(Ordering::SeqCst)
}
/// The process's pending signals (what is passed on to an `exec`'d program too).
static PENDING: AtomicU64 = AtomicU64::new(0);

/// The signal state of a thread with no thread block (a raw thread of a test).
static NO_BLOCK: SignalState = SignalState::new();

/// The calling thread's signal state.
pub(crate) fn me() -> &'static SignalState {
    match rt::tls::current() {
        // SAFETY: the block lives as long as the calling thread, which is the only one that can hold the reference (it is not passed on).
        Some(t) => unsafe { &*core::ptr::addr_of!((*t.as_ptr()).signal) },
        None => &NO_BLOCK,
    }
}

/// What the lock holds: the table, and the signalfds that say what is pending in it (`fdkinds.rs`).
struct State {
    table: Table,
    signalfds: Vec<Arc<SignalSet>>,
    threads: Threads,
    timers: Timers,
    /// The queued real-time signals that are here (`cfmt::sigrt`); the pending sets say which have any.
    rt: cfmt::sigrt::Queue,
}

impl Held<'_> {
    /// The process's timers (`ptimer`).
    pub(crate) fn timers(&mut self) -> &mut Timers {
        &mut self.state.timers
    }
}

struct Signals(Mutex<State>);

/// (the entry is let go after the lock: fields drop in order)
pub(crate) struct Held<'a> {
    // (dropped in this order: the lock, then the word that says this thread has it, then the depth)
    state: crate::sync::MutexGuard<'a, State>,
    _said: Said,
    _depth: Depth,
}

impl Signals {
    fn lock(&self) -> Held<'_> {
        let depth = Depth::raise();
        // (said before it is taken: a fault from here on is not delivered through a lock this thread has)
        me().table.fetch_add(1, Ordering::Release);
        let said = Said;
        Held {
            state: self.0.lock(),
            _said: said,
            _depth: depth,
        }
    }
}

impl core::ops::Deref for Held<'_> {
    type Target = Table;
    fn deref(&self) -> &Table {
        &self.state.table
    }
}

impl core::ops::DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Table {
        &mut self.state.table
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        // (before the lock goes: the guard inside is dropped after this)
        let pending = self.state.table.pending;
        PENDING.store(pending, Ordering::SeqCst);
        CHILD_CAUGHT.store(
            self.state.table.handler[SIGCHLD as usize] > SIG_IGN,
            Ordering::SeqCst,
        );
        // (a signalfd's event says what is pending for the process, which every thread sees. What was sent to one thread alone is that thread's to
        // find: its looks count it in, and a wait of a set asks before it sleeps, `poll.rs`)
        for s in &self.state.signalfds {
            s.publish(pending);
        }
    }
}

struct Said;

impl Drop for Said {
    fn drop(&mut self) {
        me().table.fetch_sub(1, Ordering::Release);
    }
}

/// The table's lock, for the signal thread (and `fork`, which holds it so that the signal thread is quiet over the copy of the memory).
pub(crate) fn table() -> Held<'static> {
    TABLE.lock()
}

/// In a `fork` child: let go of the lock the parent held over the copy.
pub(crate) fn fork_child_unlock_table() {
    // SAFETY: the calling thread is the copy of the one that holds it (its guard is the parent's and is never dropped here).
    unsafe { TABLE.0.force_unlock() };
    me().table.store(0, Ordering::Release);
}

impl Held<'_> {
    /// The live threads (`sigsend.rs`).
    pub(crate) fn threads(&mut self) -> &mut Threads {
        &mut self.state.threads
    }

    /// Whether a fault's signal is caught.
    pub(crate) fn catches_a_fault(&self) -> bool {
        [4, 5, 7, 8, 11]
            .iter()
            .any(|&s: &usize| self.handler[s] > SIG_IGN)
    }

    /// The lowest signal pending for `target` (stopped, its mask restored) that has a handler and may run now, taken from the pending sets.
    /// With it, if it was the thread's own and a timer waits, the thread's id (`ptimer::taken_in`).
    pub(crate) fn due(&mut self, target: &SignalState) -> Option<(c_int, Option<u64>)> {
        if target.depth.load(Ordering::SeqCst) != 0
            || target.held.load(Ordering::Relaxed) != 0
            || target.nparked.load(Ordering::Relaxed) as usize >= PARKED
        {
            return None;
        }
        let own = target.pending.load(Ordering::SeqCst);
        let handled = caught(self);
        let open = self.open(own, target.mask.load(Ordering::Relaxed) | !handled);
        if open == 0 {
            return None;
        }
        let sig = open.trailing_zeros() as c_int + 1;
        let from = if own & bit(sig) != 0 {
            target.pending.fetch_and(!bit(sig), Ordering::SeqCst);
            // (the walk for the id only when a timer asks for it)
            Some(if crate::ptimer::any_waiting(sig) {
                crate::sigsend::tid_of(self, target)
            } else {
                0
            })
        } else {
            self.pending &= !bit(sig);
            None
        };
        Some((sig, from))
    }
}

// ---- entries (the depth) ----

/// The depth raised, with nothing done as it is lowered.
struct Depth;

impl Depth {
    fn raise() -> Depth {
        me().depth.fetch_add(1, Ordering::Relaxed);
        Depth
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        // (`SeqCst`, as an entry's drop: a stop that found the depth raised resumes the thread, and `deliver_from` looks again after this)
        me().depth.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A public call of the library that takes a lock or allocates is inside this from its first line to its last: see [`enter`].
#[must_use]
pub(crate) struct Entry(());

/// Enter the library. As the outermost entry is left, the signals that became deliverable inside it are delivered.
pub(crate) fn enter() -> Entry {
    let me = me();
    if me.depth.fetch_add(1, Ordering::Relaxed) == 0 {
        me.effect.store(0, Ordering::Relaxed);
        // (what a call that is no cancellation point moved is over)
        if me.cancel.load(Ordering::Relaxed) & (crate::cancel::MOVED | crate::cancel::POINT)
            == crate::cancel::MOVED
        {
            me.cancel
                .fetch_and(!crate::cancel::MOVED, Ordering::Relaxed);
        }
    }
    Entry(())
}

impl Drop for Entry {
    fn drop(&mut self) {
        let me = me();
        // (`SeqCst`: a stop that found the depth raised resumes the thread, which must then see what was posted)
        if me.depth.fetch_sub(1, Ordering::SeqCst) != 1 || me.held.load(Ordering::Relaxed) != 0 {
            return;
        }
        leaving();
    }
}

/// The calling thread is back outside the library: deliver what became deliverable inside it, and end it if it is to be cancelled at once.
fn leaving() {
    let me = me();
    // (a `vfork` child tells the server nothing, and leaves what is owed to its parent)
    if OWED.load(Ordering::Relaxed)
        && !crate::spawn::in_vfork_child()
        && OWED.swap(false, Ordering::Acquire)
        && !crate::pids::publish()
    {
        OWED.store(true, Ordering::Release);
    }
    let open = (PENDING.load(Ordering::SeqCst) | me.pending.load(Ordering::SeqCst))
        & !me.mask.load(Ordering::Relaxed);
    if open != 0 {
        let e = errno::get();
        deliver_from(false, true);
        errno::set(e);
    }
    // (a handler's frame may be set up inside a server call of an entry, whose frames are above: it ends there first)
    if crate::cancel::async_due(me.cancel.load(Ordering::SeqCst))
        && me.calling.load(Ordering::SeqCst) == 0
    {
        crate::cancel::act();
    }
    // (a call that is no cancellation point itself, a stream's of `stdio`, over one that is)
    crate::cancel::settle();
}

/// What the signal stub calls once it has let go of its frame's area, and the heap as it lets go of a thread that was poked inside it: what was
/// sent meanwhile is delivered now.
pub(crate) extern "C" fn flush() {
    let me = me();
    if me.depth.load(Ordering::SeqCst) == 0 && me.held.load(Ordering::Relaxed) == 0 {
        leaving();
    }
}

/// Call back into the program from inside an entry (a comparison, an `atexit` function, ...): the program's code is at depth 0.
pub(crate) fn callback<R>(f: impl FnOnce() -> R) -> R {
    callback_after(0, f)
}

/// [`callback`], where a delivery has seen the signals of `seen` pending and leaves them for later, to keep their order: they run after the handler,
/// also when it waits for one of them. Only what was sent since brings a delivery here, which then takes all that is open, those too.
fn callback_after<R>(seen: u64, f: impl FnOnce() -> R) -> R {
    let me = me();
    let depth = me.depth.swap(0, Ordering::SeqCst);
    let effect = me.effect.load(Ordering::Relaxed);
    // (what was sent while the depth was raised: its stop resumed this thread, and the program's code may run long before the next look)
    if pending() & !me.mask.load(Ordering::Relaxed) & !seen != 0 {
        flush();
    }
    let r = f();
    me.depth.store(depth, Ordering::Relaxed);
    me.effect.store(effect, Ordering::Relaxed);
    r
}

/// Run `op`, which takes no lock, allocates nothing, calls nothing and only moves a few words of the program's, so that no handler and no
/// asynchronous cancellation sees it half done. Not an entry ([`enter`]): a thread is counted as holding something, as the heap counts it
/// (`rt::heap`), with plain loads and stores of its own word, and what was sent meanwhile is delivered on the way out. For a path run once a byte.
#[inline(always)]
pub(crate) fn unseen<R>(op: impl FnOnce() -> R) -> R {
    let Some(t) = rt::tls::current() else {
        return op();
    };
    // SAFETY: the calling thread's own block.
    let me = unsafe { &*core::ptr::addr_of!((*t.as_ptr()).signal) };
    let n = me.held.load(Ordering::Relaxed);
    me.held.store(n + 1, Ordering::Relaxed);
    compiler_fence(Ordering::SeqCst);
    let r = op();
    compiler_fence(Ordering::SeqCst);
    me.held.store(n, Ordering::Relaxed);
    compiler_fence(Ordering::SeqCst);
    if n == 0 && me.poke.load(Ordering::Relaxed) != 0 {
        flush();
    }
    r
}

/// The calling thread's library depth.
pub(crate) fn depth() -> u32 {
    me().depth.load(Ordering::Relaxed)
}

/// In a `fork` child, as it goes back to `fork`'s caller: the frames of the parent's entries are not unwound here, so the depth is the caller's.
pub(crate) fn fork_child_depth(depth: u32) {
    let me = me();
    me.depth.store(depth, Ordering::Relaxed);
    me.effect.store(0, Ordering::Relaxed);
    me.ran.store(0, Ordering::Relaxed);
    // (the child's own signals sent since it cleared its parent's: their stops found the depth raised)
    flush();
}

// ---- jumps ----

/// What `setjmp` records beside the registers: the parked calls older than the frame, and the depth.
#[no_mangle]
extern "C" fn __os_setjmp_mark(env: *mut u64) -> c_int {
    let me = me();
    // SAFETY: the two words of the caller's `jmp_buf` that follow the registers (`setjmp.rs`).
    unsafe {
        // (and the signal frames live below: a `siglongjmp` out of a handler drops its frame)
        env.add(PARKED_WORD).write(
            u64::from(me.nparked.load(Ordering::Relaxed))
                | u64::from(me.handler_base.load(Ordering::Relaxed)) << 16
                | u64::from(me.frames.load(Ordering::Relaxed)) << 32,
        );
        env.add(DEPTH_WORD).write(
            u64::from(me.depth.load(Ordering::Relaxed))
                | u64::from(me.calling.load(Ordering::Relaxed)) << 32
                | u64::from(me.cancel.load(Ordering::Relaxed) & crate::cancel::POINT != 0) << 33
                | u64::from(me.nest.load(Ordering::Relaxed)) << 34,
        );
    }
    0
}

/// `longjmp` to the frame of `env`: the calls parked above it are never resumed (the kernel keeps them until a fifth park or the thread's end), and
/// the depth is the frame's.
#[no_mangle]
extern "C" fn __os_longjmp_mark(env: *const u64) {
    // (a jump to where no more handlers run than when a wait under a mask of its own began leaves that wait for good, whether or not the
    // mask is saved; one inside a handler the wait ran does not. Nothing is told here: what follows tells the mask then in force)
    // SAFETY: a `jmp_buf` is `JMP_BUF_WORDS` words.
    let (frames, nest) = unsafe {
        (
            (env.add(PARKED_WORD).read() >> 32) as u32,
            (env.add(DEPTH_WORD).read() >> 34) as u32,
        )
    };
    // (the stream calls the jump leaves give up their locks, before a delivery below can run anything)
    crate::file::leave_holds(frames + nest);
    if frames + nest <= me().masked_at.load(Ordering::Relaxed) {
        me().masked_was.store(0, Ordering::SeqCst);
    }
    if frames + nest < me().under_at.load(Ordering::Relaxed) {
        me().under_at.store(0, Ordering::Relaxed);
    }
    me().nest.store(nest, Ordering::Relaxed);
    // SAFETY: a `jmp_buf` is `JMP_BUF_WORDS` words.
    if unsafe { env.add(MASK_SAVED_WORD).read() } != 0 {
        // (the entry is left before the jump: a signal the mask lets in is delivered first, as with glibc)
        let _entry = enter();
        // SAFETY: as above.
        restore_blocked(unsafe { env.add(MASK_WORD).read() });
    }
    // (a jump out of a handler may leave a wait for a child behind)
    crate::spawn::abandon_waits();
    let me = me();
    // SAFETY: as in [`__os_setjmp_mark`].
    let (word, inside) = unsafe { (env.add(PARKED_WORD).read(), env.add(DEPTH_WORD).read()) };
    let depth = inside as u32;
    let (parked, frames) = (word as u32 & 0xffff, (word >> 32) as u32);
    me.handler_base.store(word as u32 >> 16, Ordering::Relaxed);
    // (`setjmp` is the program's code, which is in no server call of the library's)
    me.in_call.store(0, Ordering::SeqCst);
    let dropped = frames < me.frames.load(Ordering::Relaxed);
    if dropped {
        me.frames.store(frames, Ordering::Relaxed);
    }
    if parked < me.nparked.load(Ordering::Relaxed) {
        me.nparked.store(parked, Ordering::Relaxed);
    }
    me.depth.store(depth, Ordering::Relaxed);
    // (a cancellation point and a server call are as they were at the `setjmp`: a jump out of a handler that interrupted them leaves them, one
    // inside the handler does not)
    me.calling
        .store((inside >> 32) as u32 & 1, Ordering::SeqCst);
    if inside >> 33 & 1 != 0 {
        me.cancel.fetch_or(crate::cancel::POINT, Ordering::SeqCst);
    } else {
        me.cancel.fetch_and(!crate::cancel::POINT, Ordering::SeqCst);
    }
    // (what a left call made of a cancellation ends with it; the request stays for the next point)
    me.cancel
        .fetch_and(!crate::cancel::ACTING, Ordering::SeqCst);
    // (a jump out of a handler leaves its mask in force where the frame saved none, and a fault's handler that is jumped out of does not
    // return: the server is told what is so)
    let mask = me.mask.load(Ordering::Relaxed);
    if dropped || recount(me) {
        frame_returns(mask);
    }
    // (a jump out of a server call leaves what an asynchronous cancellation waited for: nothing else would look again)
    crate::cancel::act_if_async();
    // (what was sent while the depth was raised, here or in the entry the jump leaves behind)
    flush();
}

/// `sigsetjmp`'s half before the registers are saved: the mask, if asked, in the words after the depth. Returns `env` (the macro names it once).
#[no_mangle]
extern "C" fn __os_sigsetjmp_mask(env: *mut u64, save: c_int) -> *mut u64 {
    let mask = me().mask.load(Ordering::Relaxed);
    // SAFETY: a `jmp_buf` is `JMP_BUF_WORDS` words.
    unsafe {
        env.add(MASK_SAVED_WORD).write(u64::from(save != 0));
        env.add(MASK_WORD).write(mask);
    }
    env
}

// ---- blocking calls ----

/// In `SignalState::handler_base`: a cancellation point's call lies under the handler.
const UNDER_POINT: u32 = 1 << 9;

/// `handler_base` for a handler that is about to run: the calls parked, whether a call's frames are there, and whether that call is a
/// cancellation point (`point`).
pub(crate) fn under_handler(me: &SignalState, point: bool) -> u32 {
    me.nparked.load(Ordering::Relaxed)
        | me.calling.load(Ordering::Relaxed) << 8
        | if point { UNDER_POINT } else { 0 }
}

/// A handler's changed `pc` has left a call for good: its cancellation marks go, and the one of the call under the handler around it
/// (`base`, as `handler_base`) stands.
fn unmark(me: &SignalState, base: u32) {
    me.cancel.fetch_and(
        !(crate::cancel::POINT | crate::cancel::ACTING),
        Ordering::SeqCst,
    );
    if base & UNDER_POINT != 0 {
        me.cancel.fetch_or(crate::cancel::POINT, Ordering::SeqCst);
    }
}

/// A server call that a handler's frame of the signal thread may be taken in: what is under it, and whether a handler's changed `pc`
/// left it. In the frame of [`block_on`], and set by the thread itself before its registers go anywhere: code that comes back into the call
/// after the stack was used again finds garbage in every frame it returns through, as on Linux.
pub(crate) struct ServerCall {
    left: AtomicBool,
    nparked: u32,
    calling: u32,
    /// The handlers running as the call was made ([`level`]): the stream holds of that level are the call's.
    level: u32,
}

/// A wait of the library's own that holds no lock (a mutex's, a condition variable's, a semaphore's): as a server call, it is one a
/// handler's changed `pc` leaves for good.
pub(crate) fn in_library_wait<R>(wait: impl FnOnce() -> R) -> R {
    let me = me();
    let record = ServerCall {
        left: AtomicBool::new(false),
        nparked: me.nparked.load(Ordering::Relaxed),
        calling: me.calling.load(Ordering::Relaxed),
        level: level(me),
    };
    let around = me
        .in_call
        .swap(core::ptr::addr_of!(record) as usize, Ordering::SeqCst);
    let r = wait();
    me.in_call.store(around, Ordering::SeqCst);
    if record.left.load(Ordering::SeqCst) {
        crate::sigctx::came_back();
    }
    r
}

/// A handler's frame taken in the server call recorded at `call` goes back with another `pc`: the call is left for good, and its marks with
/// it. No heap. No such call is made under a wait's own mask (`under_at`, `masked_was`) or in a wait for a child: one that was
/// would have to let those go here too, as [`__os_longjmp_mark`] does.
pub(crate) fn leave_server_call(call: usize, base: u32) {
    let me = me();
    // SAFETY: the address of a `ServerCall` in a frame of this thread's `block_on`, which the handler's frame was taken in.
    let call = unsafe { &*(call as *const ServerCall) };
    call.left.store(true, Ordering::SeqCst);
    me.nparked.fetch_min(call.nparked, Ordering::SeqCst);
    me.calling.store(call.calling, Ordering::SeqCst);
    // (a stream call that waited here is left with it: its stream is let go, as by `siglongjmp`)
    crate::file::leave_holds(call.level);
    unmark(me, base);
}

/// How many handlers the calling thread is inside, of both kinds.
pub(crate) fn level(me: &SignalState) -> u32 {
    me.frames.load(Ordering::Relaxed) + me.nest.load(Ordering::Relaxed)
}

fn ran_of(me: &SignalState) -> Ran {
    match me.ran.load(Ordering::Relaxed) {
        0 => Ran::Nothing,
        1 => Ran::Restart,
        _ => Ran::NoRestart,
    }
}

/// Forget what handlers ran before: what [`ran_no_handler`] then says is what ran since.
pub(crate) fn clear_ran() {
    me().ran.store(0, Ordering::Relaxed);
}

/// Whether no handler has run since [`clear_ran`] (`sem_wait` is `EINTR` for any).
pub(crate) fn ran_no_handler() -> bool {
    ran_of(me()) == Ran::Nothing
}

/// After a wait of the library's own that `thread_interrupt` ended: run the handlers, and say whether the wait goes on (none ran, or every one had
/// `SA_RESTART`).
pub(crate) fn restarts_after_wait() -> bool {
    clear_ran();
    deliver();
    step(Answer::Wait, Call::Restartable, ran_of(me())) == Step::WaitAgain
}

/// Every blocking system call of the library that asks a server something (`rt::rpc` makes each through this): the handlers run while the thread is
/// interrupted, and the call goes on as `cfmt::sigwait::step` says. A call the server has is followed to its end; one it never read is sent again,
/// or given up with NOT_DELIVERED (`EINTR`) after a handler without `SA_RESTART`, unless the call is `whole` or the library entry has had an effect.
fn block_on(
    whole: bool,
    first: Option<u64>,
    attempt: &mut rt::rpc::Attempt,
) -> Result<(usize, usize), CallError> {
    let me = me();
    let _depth = Depth::raise();
    // (a call made by a handler leaves what the call it interrupted has heard as it was)
    let outer = me.ran.load(Ordering::Relaxed);
    let mut kept = first;
    // (a handler run in the call may `fork`: the child has none of the parent's kept calls, nor places for them. Each kept id is
    // known by the generation of the attempt that first answered it, and the child sends nothing that was asked before the `fork`)
    let born = crate::poll::forks();
    let mut kept_in = (first, born);
    // whether the call was already resumed for a NO_MEMORY that kept it (WN6)
    let mut resumed_for_memory = false;
    // the place of this call's id among the parked ones
    let mut slot: Option<(usize, u64)> = None;
    let r = loop {
        let forks = crate::poll::forks();
        if slot.is_some_and(|(_, of)| of != forks) {
            slot = None;
        }
        me.ran.store(0, Ordering::Relaxed);
        let depth = me.depth.load(Ordering::Relaxed);
        // (the place this call's id would be parked in is taken for as long as a handler can run while the call is made)
        let open = me.held.load(Ordering::Relaxed) == 0;
        let n = me.nparked.load(Ordering::Relaxed);
        let reserved = open && slot.is_none() && (n as usize) < PARKED;
        if reserved {
            me.nparked.store(n + 1, Ordering::SeqCst);
        }
        let calling = me.calling.load(Ordering::Relaxed);
        let record = ServerCall {
            left: AtomicBool::new(false),
            nparked: slot.map_or(n, |(i, _)| i as u32),
            calling,
            level: level(me),
        };
        let around = me.in_call.load(Ordering::Relaxed);
        if open {
            me.in_call
                .store(core::ptr::addr_of!(record) as usize, Ordering::SeqCst);
            me.calling.store(1, Ordering::SeqCst);
            me.depth.store(0, Ordering::SeqCst);
        }
        let resumes = kept;
        let r = attempt(kept);
        me.depth.store(depth, Ordering::SeqCst);
        me.in_call.store(around, Ordering::SeqCst);
        // (a handler sent the thread elsewhere out of this call, and it has come back)
        if record.left.load(Ordering::SeqCst) {
            crate::sigctx::came_back();
        }
        me.calling.store(calling, Ordering::SeqCst);
        if reserved && crate::poll::forks() == forks {
            me.nparked.store(n, Ordering::SeqCst);
        }
        // (the kernel knows the id only in the process that made the call: the server has read the request and the parent takes
        // its reply, so the child is answered as interrupted, with no id to resume, and nothing is sent again, `SA_RESTART` or not)
        if resumes.is_some()
            && crate::poll::forks() != kept_in.1
            && matches!(r, Err(CallError::Status(s))
                if s == Status::BadState.code() || s == Status::BadHandle.code())
        {
            break Err(CallError::Status(Status::Interrupted.code()));
        }
        if let Err(CallError::Interrupted(id) | CallError::Kept(_, id)) = r {
            if kept_in.0 != Some(id) {
                kept_in = (Some(id), forks);
            }
        }
        match r {
            Err(CallError::Interrupted(id)) => {
                if slot.is_none() {
                    let n = me.nparked.load(Ordering::Relaxed) as usize;
                    if n < PARKED {
                        me.nparked.store(n as u32 + 1, Ordering::Relaxed);
                        slot = Some((n, crate::poll::forks()));
                    }
                }
                if let Some((i, _)) = slot {
                    me.parked[i].store(id, Ordering::Relaxed);
                }
                deliver_from(true, false);
                kept = Some(id);
                // (a cancelled thread leaves a call that has done nothing for it; the kernel keeps the id until a fifth park or its end)
                if !whole && me.effect.load(Ordering::Relaxed) == 0 && crate::cancel::interrupts() {
                    break Err(CallError::Interrupted(id));
                }
            }
            // (WN6: NO_MEMORY with the call's id: the request was delivered and the call is kept, the kernel having had no room to take the reply. It
            // is resumed as for INTERRUPTED, which sends nothing, and only once; a resume refused at its own entry answers no id, and the call is
            // still said to be kept, so that nothing takes its request for unsent: `cfmt::sigwait::short_of_memory`)
            Err(CallError::Kept(s, id)) if s == Status::NoMemory.code() => {
                match short_of_memory(true, kept.is_some(), resumed_for_memory) {
                    Short::Resume => {
                        resumed_for_memory = true;
                        kept = Some(id);
                    }
                    _ => break Err(CallError::Kept(s, id)),
                }
            }
            Err(CallError::Status(s)) if s == Status::NoMemory.code() => {
                break Err(
                    match (
                        short_of_memory(false, kept.is_some(), resumed_for_memory),
                        kept,
                    ) {
                        (Short::Kept, Some(id)) => CallError::Kept(s, id),
                        _ => CallError::Status(s),
                    },
                );
            }
            Err(CallError::Status(s)) if kept.is_none() && s == Status::NotDelivered.code() => {
                deliver_from(true, false);
                // (a `fork` child's: the request may carry the end of a channel that is the parent's wait's too)
                if crate::poll::forks() != born {
                    break Err(CallError::Status(Status::Interrupted.code()));
                }
                let call = if whole || me.effect.load(Ordering::Relaxed) != 0 {
                    Call::Whole
                } else {
                    Call::Restartable
                };
                if step(Answer::NotDelivered, call, ran_of(me)) != Step::Send
                    || (call == Call::Restartable && crate::cancel::interrupts())
                {
                    break r;
                }
            }
            r => break r,
        }
    };
    if r.is_ok() {
        me.effect.store(1, Ordering::Relaxed);
    }
    if let Some((i, of)) = slot {
        if of == crate::poll::forks() {
            me.nparked.store(i as u32, Ordering::Relaxed);
        }
    }
    me.ran.store(outer, Ordering::Relaxed);
    r
}

/// The signal state a `vfork` child must not change for its parent: saved when `vfork` is called, put back when the child ends
/// (the signals that arrived meanwhile stay pending).
static VFORK_SAVED: Mutex<Option<Table>> = Mutex::new(None);

/// The dispositions the `vfork` child has set (a bit a signal): only those are put back, so that what another thread sets meanwhile
/// stays. (Its mask is the calling thread's, and is always put back.)
static CHILD_SET: AtomicU64 = AtomicU64::new(0);

fn child_sets(sig: c_int) {
    if crate::spawn::in_vfork_child() {
        CHILD_SET.fetch_or(bit(sig), Ordering::Relaxed);
    }
}

/// The signal state of the thread that is a `vfork` child now (0: none), for a delivery made by another thread.
static VFORK_THREAD: AtomicUsize = AtomicUsize::new(0);

/// The signal thread has reset `sig` to its default as it delivered it to `target` (`SA_RESETHAND`): a `vfork` child's reset is put back.
pub(crate) fn reset_by_delivery(target: &SignalState, sig: c_int) {
    if target as *const SignalState as usize == VFORK_THREAD.load(Ordering::Relaxed) {
        CHILD_SET.fetch_or(bit(sig), Ordering::Relaxed);
    }
}

/// The mask of the thread that called `vfork` (a `vfork` child runs on it).
static VFORK_MASK: AtomicU64 = AtomicU64::new(0);
/// Its alternate stack, likewise.
static VFORK_ALTSTACK: (AtomicUsize, AtomicUsize) = (AtomicUsize::new(0), AtomicUsize::new(0));

pub fn vfork_save() {
    CHILD_SET.store(0, Ordering::Relaxed);
    VFORK_THREAD.store(me() as *const SignalState as usize, Ordering::Relaxed);
    VFORK_MASK.store(me().mask.load(Ordering::Relaxed), Ordering::Relaxed);
    VFORK_ALTSTACK
        .0
        .store(me().altstack_sp.load(Ordering::Relaxed), Ordering::Relaxed);
    VFORK_ALTSTACK.1.store(
        me().altstack_size.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    let now = *TABLE.lock();
    *VFORK_SAVED.lock() = Some(now);
}

pub fn vfork_restore() {
    if let Some(saved) = VFORK_SAVED.lock().take() {
        me().altstack_sp
            .store(VFORK_ALTSTACK.0.load(Ordering::Relaxed), Ordering::Relaxed);
        me().altstack_size
            .store(VFORK_ALTSTACK.1.load(Ordering::Relaxed), Ordering::Relaxed);
        let set = CHILD_SET.load(Ordering::Relaxed);
        let mut t = TABLE.lock();
        for s in 1..=64 {
            if set & bit(s) != 0 {
                let s = s as usize;
                t.handler[s] = saved.handler[s];
                t.mask[s] = saved.mask[s];
                t.flags[s] = saved.flags[s];
            }
        }
        // (whatever changed it: `sigprocmask`, or a handler the child ended in)
        me().mask
            .store(VFORK_MASK.load(Ordering::Relaxed), Ordering::Relaxed);
        VFORK_THREAD.store(0, Ordering::Relaxed);
        drop(t);
        // (only now: until the table is the parent's again, `sigchld_action` reads what was saved)
        CHILD_SET.store(0, Ordering::Release);
    }
}

fn bit(sig: c_int) -> u64 {
    1u64 << (sig - 1)
}

/// Start-up, on the initial thread.
pub fn init() {
    rt::rpc::set_blocking(block_on);
    rt::rpc::set_interrupted(|| {
        deliver();
        !crate::cancel::interrupts()
    });
    rt::heap::set_poked(flush_if_outside);
    initial_is_me();
}

/// What the heap calls as it lets go of a thread that was poked while it was in it.
fn flush_if_outside() {
    flush();
}

/// The first thread's signal state.
pub(crate) fn initial() -> Option<&'static SignalState> {
    let at = INITIAL.load(Ordering::Relaxed) as *const SignalState;
    // SAFETY: the first thread's block lives as long as the process.
    (!at.is_null()).then(|| unsafe { &*at })
}

/// The initial thread's signal state (`sigsend.rs` looks at it first).
static INITIAL: AtomicUsize = AtomicUsize::new(0);

/// For each signal, the program's threads that do not block it. The process server is told as blocked what **every** thread blocks: a signal
/// that some thread would take is one the program takes.
static UNBLOCKED: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

fn initial_is_me() {
    let me = me();
    INITIAL.store(me as *const SignalState as usize, Ordering::Relaxed);
    recount(me);
}

pub(crate) fn is_initial(t: &SignalState) -> bool {
    t as *const SignalState as usize == INITIAL.load(Ordering::Relaxed)
}

/// Count `t` as blocking `mask`. True if a signal is now blocked by all that was not, or the other way.
fn count(t: &SignalState, mask: u64) -> bool {
    // (under a call's temporary mask, what the mask that comes back blocks is told as blocked too: [`mask_for_wait`])
    let mask = mask | t.masked_was.load(Ordering::SeqCst);
    // (a `vfork` child's mask is undone when it goes: nothing of it is counted)
    if crate::spawn::in_vfork_child() {
        return false;
    }
    let now = if t.gone.load(Ordering::SeqCst) != 0 || t.library.load(Ordering::Relaxed) != 0 {
        0
    } else {
        !mask
    };
    let was = t.counted.swap(now, Ordering::SeqCst);
    let mut crossed = false;
    let mut left = now ^ was;
    while left != 0 {
        let n = left.trailing_zeros() as usize;
        if now & (1 << n) != 0 {
            crossed |= UNBLOCKED[n].fetch_add(1, Ordering::SeqCst) == 0;
        } else {
            crossed |= UNBLOCKED[n].fetch_sub(1, Ordering::SeqCst) == 1;
        }
        left &= left - 1;
    }
    crossed
}

/// [`count`] `t` by its mask (and after it has started, or ended).
pub(crate) fn recount(t: &SignalState) -> bool {
    count(t, t.mask.load(Ordering::SeqCst))
}

/// The calling thread's mask has changed: the server is told if it matters to it.
fn mask_changed() {
    if recount(me()) && !crate::pids::publish() {
        OWED.store(true, Ordering::Release);
    }
}

/// [`recount`] by the signal thread, of a thread whose mask it has written: the server is told when the signal thread next can.
pub(crate) fn recount_for(t: &SignalState) {
    if recount(t) {
        OWED.store(true, Ordering::Release);
        TELL.store(true, Ordering::Release);
    }
}

/// The signal thread has something to tell the server (it does so with no lock held, and leaves it if another is telling).
static TELL: AtomicBool = AtomicBool::new(false);

pub(crate) fn tell_if_owed() {
    if TELL.swap(false, Ordering::AcqRel) && crate::pids::try_publish() {
        OWED.store(false, Ordering::Release);
    }
}

fn blocked_by_all() -> u64 {
    UNBLOCKED
        .iter()
        .enumerate()
        .filter(|(_, n)| n.load(Ordering::SeqCst) == 0)
        .fold(0, |set, (i, _)| set | 1 << i)
}

/// A fault's handler is returning, and the signal thread is to put `mask` back: the server is told now, on this thread, as of then (and
/// of a disposition that was reset when the handler was entered). With a library lock held, the fault was inside the library and the
/// lock may be the one this takes: it is told as the library is left.
pub(crate) fn frame_returns(mask: u64) {
    let me = me();
    count(me, mask & !(bit(SIGKILL) | bit(SIGSTOP)));
    if me.held.load(Ordering::Relaxed) != 0 {
        OWED.store(true, Ordering::Release);
        return;
    }
    if !crate::pids::publish() {
        OWED.store(true, Ordering::Release);
    }
}

/// The server has not been told of a change made where no lock could be taken: it is told as the outermost entry is left.
static OWED: AtomicBool = AtomicBool::new(false);

/// Put back the mask [`swap_blocked`] answered.
pub fn restore_blocked(old: u64) {
    // (telling the process server is a call of its own: the errno of the call the mask was for stays)
    let e = errno::get();
    swap_blocked(old);
    errno::set(e);
}

/// Run `f`, a call of the library's own inside another (or at its edge): signals are not delivered as it is left, and it is no effect of
/// the call around it.
pub(crate) fn quietly<R>(f: impl FnOnce() -> R) -> R {
    let _depth = Depth::raise();
    let me = me();
    let effect = me.effect.load(Ordering::Relaxed);
    let r = f();
    me.effect.store(effect, Ordering::Relaxed);
    r
}

/// Whether the calling thread blocks signal `s`.
pub(crate) fn thread_blocks(s: u32) -> bool {
    me().mask.load(Ordering::SeqCst) & bit(s as _) != 0
}

/// The signals that are caught, ignored and blocked (bit `n - 1` for signal `n`), as the process server is told them.
pub fn sets() -> (u64, u64, u64) {
    let t = TABLE.lock();
    let (mut caught, mut ignored) = (0, 0);
    for s in 1..=64 {
        match t.handler[s as usize] {
            h if h == SIG_DFL => {}
            h if h == SIG_IGN => ignored |= bit(s),
            _ => caught |= bit(s),
        }
    }
    // (a caught signal is sent to this process blocked or not: saying it is blocked would only be more to say)
    (caught, ignored, blocked_by_all() & !caught)
}

/// What was held back of `sig` for the thread `to` (0: the process) is not pending there, unless more that can be taken is
/// behind it: a bit of another's, with or without a record, stays.
fn unpend(t: &mut Held<'_>, sig: c_int, to: u64) {
    if t.state.rt.more(sig, to) || crate::ptimer::any_waiting(sig) {
        return;
    }
    if to == 0 {
        t.pending &= !bit(sig);
        PENDING.store(t.pending, Ordering::SeqCst);
    } else {
        me().pending.fetch_and(!bit(sig), Ordering::SeqCst);
    }
}

/// `sig`, held back for an `exec` that does not take it (for the thread `to`, 0: the process), is pending again: unless it has
/// been ignored since.
fn still_ours(t: &mut Held<'_>, sig: c_int, to: u64) {
    if ignores(t, sig) {
        drop_if_ignored(t, sig);
    } else if to != 0 {
        me().pending.fetch_or(bit(sig), Ordering::SeqCst);
    } else if t.state.rt.more(sig, 0) {
        t.pending |= bit(sig);
        PENDING.store(t.pending, Ordering::SeqCst);
        crate::sigsend::route(t, sig);
    }
}

/// The signals pending for this thread and the process, taken: an `exec` hands them to the new program. Queued real-time ones
/// are the server's to keep: its batches are given back to it, and the program's own are queued there, with their values. No
/// lock of the library's is held over a call to the server (a signal that interrupts one takes the table's). Err: an errno; what
/// the server did not take is still here.
pub(crate) fn take_all_pending(pidd: u64) -> Result<u64, c_int> {
    let mine = queue_of(me());
    // what of the server's batches is here, held back from the other threads until it is the server's again
    let mut batches = [None::<u32>; 64];
    let (mask, locals) = {
        // (with the connection's reader held, an acknowledgement it could not write is noted: what was written was written)
        let _one = crate::reactor::fork_lock();
        let mut t = TABLE.lock();
        if crate::reactor::unacked() {
            return Err(12);
        }
        t.state
            .rt
            .hold_back(|sig, taken| batches[sig as usize - 1] = Some(taken));
        // (held back: not pending here meanwhile, or a wait would be given a signal with nothing behind it)
        for (i, b) in batches.iter().enumerate() {
            if b.is_some() {
                unpend(&mut t, i as c_int + 1, 0);
            }
        }
        (me().mask.load(Ordering::SeqCst), t.state.rt.locals(mine))
    };
    let mut refused = None;
    for (i, taken) in batches.iter().enumerate() {
        let Some(taken) = *taken else { continue };
        let sig = i as c_int + 1;
        let gone = refused.is_none() && rt::pid::give_back(pidd, sig as u32, taken);
        let mut t = TABLE.lock();
        t.state.rt.given(sig, gone);
        if !gone {
            refused = Some(12);
            still_ours(&mut t, sig, 0);
        }
    }
    // (this thread alone goes on into the new program: what it blocks is what is blocked for what follows, so that nothing
    // queued here meets a default in the server)
    if refused.is_none() && locals != 0 && !crate::pids::tell_mask(mask) {
        refused = Some(12);
    }
    // (as many as there were: another thread's that come now go with the program)
    for _ in 0..locals {
        if refused.is_some() {
            break;
        }
        // (held back while it is queued: nobody else takes it, and what goes is that one)
        let next = {
            let mut t = TABLE.lock();
            let next = t.state.rt.hold_local(mine);
            if let Some((sig, to, _)) = next {
                unpend(&mut t, sig, to);
            }
            next
        };
        let Some((sig, to, record)) = next else { break };
        let queued = rt::pid::queue(
            pidd,
            crate::pids::pid(),
            sig as u32,
            record.code,
            record.value,
        );
        let mut t = TABLE.lock();
        t.state.rt.done_local(sig, queued.is_ok());
        if let Err(e) = queued {
            refused = Some(crate::spawn::queue_errno(e));
            still_ours(&mut t, sig, to);
        }
    }
    if let Some(e) = refused {
        // (what was held back is pending again: a `sigwait` that looked meanwhile looks again)
        crate::reactor::changed();
        return Err(e);
    }
    let mut t = TABLE.lock();
    let bits = t.pending | me().pending.swap(0, Ordering::SeqCst);
    t.pending = 0;
    Ok(bits)
}

/// What the `exec` that started this program kept: `blocked` is the calling (initial) thread's mask and `ignored` are ignored. Before the
/// server is told of anything ([`crate::pids::init`]).
pub(crate) fn inherit(blocked: u64, ignored: u64) {
    {
        let mut t = TABLE.lock();
        for s in 1..=64 {
            if ignored & bit(s) != 0 {
                t.handler[s as usize] = SIG_IGN;
            }
        }
        me().mask.store(blocked, Ordering::Relaxed);
    }
    recount(me());
}

/// In a `fork` child: nothing is pending, no `alarm` runs (POSIX), and only the calling thread is counted. The handler table and the mask are
/// the parent's, as they must be.
pub fn fork_child() -> bool {
    TELL.store(false, Ordering::Relaxed);
    for n in &UNBLOCKED {
        n.store(0, Ordering::SeqCst);
    }
    me().counted.store(0, Ordering::SeqCst);
    let me = me();
    me.pending.store(0, Ordering::SeqCst);
    me.nparked.store(0, Ordering::Relaxed);
    me.poke.store(0, Ordering::SeqCst);
    me.cancel.fetch_and(
        crate::cancel::DISABLED | crate::cancel::ASYNC,
        Ordering::SeqCst,
    );
    // (the thread that forked is the child's initial thread)
    initial_is_me();
    let (caught_fault, caught_any) = {
        let mut t = TABLE.lock();
        t.pending = 0;
        t.state.rt.clear();
        crate::sigsend::fork_child(&mut t);
        crate::ptimer::fork_child(t.timers());
        (t.catches_a_fault(), caught(&t) != 0)
    };
    *VFORK_SAVED.lock() = None;
    let ready = crate::sigthread::fork_child(caught_fault, caught_any);
    crate::ptimer::fork_child_limits();
    ready
}

/// Whether the child of a `fork` made now needs its signal thread before it runs on: a handler is caught, or one is running. Under the
/// table's lock.
pub(crate) fn fork_needs_thread(t: &Held<'_>) -> bool {
    me().frames.load(Ordering::Relaxed) != 0 || t.catches_a_fault() || caught(t) != 0
}

pub fn own_pid() -> u32 {
    crate::pids::pid()
}

/// Who sent a pending signal: the sender's process (0: the system, or passed on by the shell), `si_code` (`SI_*`, or `CLD_*`),
/// for `SIGCHLD` the child's status, and `sigqueue`'s value.
#[derive(Clone, Copy, Default)]
pub struct Sender {
    pub pid: u32,
    pub code: i8,
    pub status: u8,
    pub value: u64,
}

/// The sender of each pending signal, packed; written under the table's lock as the signal becomes pending (a signal that is
/// pending already keeps its first, as on Linux).
static SENDERS: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
/// The value of each, beside it (`si_value`: the child's status for `SIGCHLD`).
static VALUES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

fn say_sender(sig: c_int, from: Sender) {
    let packed =
        u64::from(from.pid) | u64::from(from.code as u8) << 32 | u64::from(from.status) << 40;
    SENDERS[sig as usize - 1].store(packed, Ordering::Relaxed);
    let value = if sig == SIGCHLD {
        u64::from(from.status)
    } else {
        from.value
    };
    VALUES[sig as usize - 1].store(value, Ordering::Relaxed);
}

/// What `siginfo` says of an instance of a signal that has been taken, and the timer's count if a timer raised it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Instance {
    pub(crate) code: i32,
    pub(crate) pid: u32,
    pub(crate) status: u8,
    pub(crate) value: u64,
    pub(crate) timer: Option<crate::ptimer::Taken>,
}

impl Instance {
    fn of_sender(sig: c_int) -> Instance {
        let packed = SENDERS[sig as usize - 1].load(Ordering::Relaxed);
        Instance {
            pid: packed as u32,
            code: i32::from((packed >> 32) as u8 as i8),
            status: (packed >> 40) as u8,
            value: VALUES[sig as usize - 1].load(Ordering::Relaxed),
            timer: None,
        }
    }

    fn of_timer(timer: crate::ptimer::Taken) -> Instance {
        Instance {
            code: i32::from(SI_TIMER),
            value: timer.value as u64,
            timer: Some(timer),
            ..Instance::default()
        }
    }
}

/// A thread's name in the queue of real-time signals.
fn queue_of(t: &SignalState) -> u64 {
    core::ptr::from_ref(t) as usize as u64
}

/// Take one instance of `sig`, whose bit has just been taken from a pending set: that of the thread `target` (`from`: its id, for
/// its timers) or the process's (`None`). A real-time one with more behind it is pending again, where it was. The caller holds the table's lock, the same hold
/// as the taking.
pub(crate) fn instance(
    t: &mut Held<'_>,
    sig: c_int,
    from: Option<u64>,
    target: &SignalState,
) -> Instance {
    if sig < cfmt::sigrt::FIRST {
        return match crate::ptimer::taken_in(t.timers(), sig, from) {
            Some(timer) => Instance::of_timer(timer),
            None => Instance::of_sender(sig),
        };
    }
    let to = from.map_or(0, |_| queue_of(target));
    let timer = crate::ptimer::oldest_waiting(t.timers(), sig, from);
    let got = match t.state.rt.take(sig, to, timer.map(|w| w.0)) {
        cfmt::sigrt::Taken::Record {
            record,
            batch_done,
            more: _,
        } => {
            if batch_done {
                // (under the lock: what is said of a batch is said in the order it was done, before an `exec` looks)
                crate::reactor::acknowledge(bit(sig));
                // (whatever the batch said: more may have been queued since it was written)
                crate::reactor::expect(bit(sig));
            }
            Instance {
                code: record.code,
                pid: record.pid,
                value: record.value,
                ..Instance::default()
            }
        }
        cfmt::sigrt::Taken::Timer => timer
            .and_then(|w| crate::ptimer::take_one_timer(t.timers(), sig, w.1))
            .map_or_else(|| Instance::of_sender(sig), Instance::of_timer),
        cfmt::sigrt::Taken::Bare | cfmt::sigrt::Taken::Nothing => Instance::of_sender(sig),
    };
    if t.state.rt.more(sig, to) || crate::ptimer::oldest_waiting(t.timers(), sig, from).is_some() {
        match from {
            Some(_) => {
                target.pending.fetch_or(bit(sig), Ordering::SeqCst);
            }
            None => {
                t.pending |= bit(sig);
                PENDING.store(t.pending, Ordering::SeqCst);
                crate::sigsend::route(t, sig);
            }
        }
    }
    got
}

/// A batch of queued real-time signals from the server, of one sender: pending for the process. It is acknowledged when the
/// program has taken the last of it, and the server sends the next then.
pub(crate) fn post_batch(
    sig: c_int,
    records: impl Iterator<Item = cfmt::sigrt::Record>,
    more: bool,
) {
    let mut t = TABLE.lock();
    if (cfmt::sigrt::FIRST..=cfmt::sigrt::LAST).contains(&sig) {
        crate::reactor::arrived(bit(sig));
    }
    if t.state.rt.set_batch(sig, records, sent_now(), more) {
        t.pending |= bit(sig);
        PENDING.store(t.pending, Ordering::SeqCst);
        crate::sigsend::route(&mut t, sig);
    } else if (cfmt::sigrt::FIRST..=cfmt::sigrt::LAST).contains(&sig) {
        crate::reactor::acknowledge(bit(sig));
        if more {
            crate::reactor::expect(bit(sig));
        }
    }
}

/// The thread `target` ends: what was queued for it goes.
pub(crate) fn drop_queued(h: &mut Held<'_>, target: &SignalState) {
    h.state.rt.drop_thread(queue_of(target));
}
/// Make `sig` pending for the process (it is delivered at the next check of a thread that does not block it).
pub fn post(sig: c_int) {
    post_from(sig, Sender::default());
}

/// [`post`], with who sent it. (It rings no bell: the reactor posts from under its lock, where the waiters are told by its own bookkeeping; any other poster
/// must call `reactor::changed()` after it, as `raise` and the signal thread do, for a `sigwait` to hear.)
pub fn post_from(sig: c_int, from: Sender) {
    if (1..=64).contains(&sig) {
        let mut t = TABLE.lock();
        make_pending(&mut t, sig, from);
        // (raised with no record: one instance of a real-time one)
        t.state.rt.raise_bare(sig);
        crate::sigsend::route(&mut t, sig);
    }
}

/// [`post`] by one who holds the table's lock (and calls `reactor::changed()` once it has let go).
pub(crate) fn post_held(t: &mut Held<'_>, sig: c_int) {
    make_pending(t, sig, Sender::default());
    crate::sigsend::route(t, sig);
}

fn make_pending(t: &mut Held<'_>, sig: c_int, from: Sender) {
    if t.pending & bit(sig) == 0 {
        say_sender(sig, from);
    }
    t.pending |= bit(sig);
    // (published before a thread's mask is read to route it: a thread that blocks it meanwhile then sees it pending, and reroutes)
    PENDING.store(t.pending, Ordering::SeqCst);
}

/// The process's pending set, as the last change of the table left it.
pub(crate) fn process_pending() -> u64 {
    PENDING.load(Ordering::SeqCst)
}

/// Mark the process's signals `bits` for the thread `t` to look at (the table's lock is held).
pub(crate) fn poke_for(h: &Held<'_>, t: &SignalState, bits: u64) {
    PENDING.store(h.pending, Ordering::SeqCst);
    waitcore::sigpoke::post(&PENDING, &t.poke, bits);
}

/// `si_code`s of a signal a process makes for itself.
const SI_USER: i8 = 0;
const SI_QUEUE: i8 = -1;
const SI_TKILL: i8 = -6;
pub(crate) const SI_TIMER: i8 = -2;

fn own_sender(code: i8) -> Sender {
    let pid = match own_pid() {
        0 => getpid() as u32,
        p => p,
    };
    Sender {
        pid,
        code,
        ..Sender::default()
    }
}

/// The count of the signals sent to a thread.
static SENT: AtomicU64 = AtomicU64::new(0);

/// The next number of that count: later than every signal sent so far.
pub(crate) fn sent_now() -> u64 {
    SENT.fetch_add(1, Ordering::SeqCst) + 1
}

/// Make `sig` pending for the thread whose state is `to`, and poke it. One that is pending already keeps when it was sent. The caller holds the
/// table's lock: the number, the stamp and the bit are one step among senders.
pub(crate) fn send_to_thread(to: &SignalState, sig: c_int) {
    mark_thread(to, sig);
    waitcore::sigpoke::post(&to.pending, &to.poke, bit(sig));
}

/// [`send_to_thread`] with no poke: the signal is due with the next wait that ends.
fn mark_thread(to: &SignalState, sig: c_int) {
    if to.pending.load(Ordering::SeqCst) & bit(sig) == 0 {
        let now = sent_now();
        to.stamp[sig as usize - 1].store(now, Ordering::SeqCst);
        to.pending.fetch_or(bit(sig), Ordering::SeqCst);
    }
}

/// [`mark_thread`] for a sender that holds nothing (a test hook).
pub(crate) fn send_quiet(to: &SignalState, sig: c_int) {
    let t = TABLE.lock();
    mark_thread(to, sig);
    drop(t);
}

/// The calling thread (a name for it), and when the newest of the signals of `mask` sent to it alone and still pending was sent, or `since` if that
/// is later (0: none is pending).
pub(crate) fn own_newest((mask, since): (u64, u64)) -> (usize, u64) {
    let me = me();
    let own = me.pending.load(Ordering::SeqCst) & mask;
    let newest = (0..64)
        .filter(|&s| own & (1 << s) != 0)
        .map(|s| me.stamp[s].load(Ordering::SeqCst))
        .max()
        .map_or(0, |t| t.max(since));
    (core::ptr::from_ref(me) as usize, newest)
}

/// A signal for the calling thread (`raise`, `abort`, `SIGPIPE`).
fn post_thread(sig: c_int, code: i8) {
    let me = me();
    let mut t = TABLE.lock();
    let from = own_sender(code);
    if me.pending.load(Ordering::SeqCst) & bit(sig) == 0 {
        say_sender(sig, from);
    }
    // (with no room for a record, it is pending with no more than the sender's word of it)
    let _ = queue_thread(&mut t, me, sig, from);
    send_to_thread(me, sig);
    drop(t);
}

/// Queue a real-time signal for the thread `target`, if it is one it keeps: blocked or caught. False: no memory.
#[must_use]
fn queue_thread(t: &mut Held<'_>, target: &SignalState, sig: c_int, from: Sender) -> bool {
    if sig < cfmt::sigrt::FIRST
        || target.mask.load(Ordering::SeqCst) & bit(sig) == 0 && t.handler[sig as usize] <= SIG_IGN
    {
        return true;
    }
    let record = cfmt::sigrt::Record {
        code: i32::from(from.code),
        pid: from.pid,
        value: from.value,
    };
    t.state
        .rt
        .push_local(sig, queue_of(target), record, sent_now())
}

/// Queue a signal of the program's own for itself (`sigqueue`, `kill`): pending for the process, and delivered here if this thread
/// does not block it. False: no memory (a real-time one with no record).
fn queue_self(sig: c_int, from: Sender) -> bool {
    let queued = {
        let mut t = TABLE.lock();
        let record = cfmt::sigrt::Record {
            code: i32::from(from.code),
            pid: from.pid,
            value: from.value,
        };
        let queued = sig < cfmt::sigrt::FIRST || t.state.rt.push_local(sig, 0, record, sent_now());
        if queued {
            make_pending(&mut t, sig, from);
            // (a caller that can take it does, before the call returns)
            if me().mask.load(Ordering::Relaxed) & bit(sig) != 0 {
                crate::sigsend::route(&mut t, sig);
            }
        }
        queued
    };
    if queued {
        crate::reactor::changed();
        deliver_as_left();
    }
    queued
}

/// `kill` of the process by itself: sent to the process, and delivered here if this thread does not block it.
pub fn kill_self(sig: c_int) -> c_int {
    if sig == 0 {
        return 0;
    }
    if !valid(sig) {
        errno::set(22);
        return -1;
    }
    let from = own_sender(SI_USER);
    if !queue_self(sig, from) {
        // (`kill` does not fail for want of memory: one instance with no record)
        post_from(sig, from);
        crate::reactor::changed();
        deliver_as_left();
    }
    0
}

/// The signals pending for the calling thread and for the process, blocked ones too.
pub fn pending() -> u64 {
    PENDING.load(Ordering::SeqCst) | me().pending.load(Ordering::SeqCst)
}

/// The signals sent to the calling thread alone.
pub(crate) fn own_pending() -> u64 {
    me().pending.load(Ordering::SeqCst)
}

/// Take `sig` from the thread's set, or else the process's. The caller holds the table's lock. The calling thread's id if it was the thread's.
fn take_one(t: &mut Held<'_>, sig: c_int) -> Option<u64> {
    let me = me();
    if me.pending.load(Ordering::SeqCst) & bit(sig) != 0 {
        me.pending.fetch_and(!bit(sig), Ordering::SeqCst);
        Some(crate::thread::my_tid())
    } else {
        t.pending &= !bit(sig);
        None
    }
}

/// A signalfd's set is told of every change of what is pending from now on, and of what is pending now.
pub fn watch_signals(s: Arc<SignalSet>) {
    TABLE.lock().state.signalfds.push(s);
}

/// A signalfd has been closed.
pub fn unwatch_signals(s: &Arc<SignalSet>) {
    TABLE.lock().state.signalfds.retain(|x| !Arc::ptr_eq(x, s));
}

/// A signalfd's mask has changed: publish again (the lock's release does), and have the threads asleep in its read look at it.
pub fn publish_signals(s: &Arc<SignalSet>) {
    let mut t = TABLE.lock();
    crate::sigsend::mask_of_set_changed(&mut t, Arc::as_ptr(s) as usize);
}

/// In a `fork` child, before its pending signals are cleared: each signalfd gets an event of this process's own.
pub fn renew_signalfds() {
    for s in &TABLE.lock().state.signalfds {
        s.renew();
    }
}

/// Take the lowest pending signal of `mask`, if there is one (`signalfd`'s read).
pub(crate) fn take_pending(mask: u64) -> Option<(c_int, Instance)> {
    crate::reactor::check();
    crate::reactor::catch_up();
    let mut t = TABLE.lock();
    let m = (t.pending | me().pending.load(Ordering::SeqCst)) & mask;
    if m == 0 {
        return None;
    }
    let sig = m.trailing_zeros() as c_int + 1;
    let from = take_one(&mut t, sig);
    let got = instance(&mut t, sig, from, me());
    drop(t);
    // (what is behind a batch this finished is here for a `poll` that does not wait)
    crate::reactor::catch_up();
    Some((sig, got))
}

/// Block exactly `mask` (`SIGKILL` and `SIGSTOP` never): the mask that was.
pub fn swap_blocked(mask: u64) -> u64 {
    let old = me()
        .mask
        .swap(mask & !(bit(SIGKILL) | bit(SIGSTOP)), Ordering::SeqCst);
    crate::sigsend::masks_changed(old);
    mask_changed();
    if old & !mask != 0 {
        crate::reactor::check();
    }
    old
}

/// The signals whose default, not caught and not ignored, ends or stops the program: those of which the server must be told.
fn default_acts() -> u64 {
    use cfmt::sigtab::Action;
    let t = TABLE.lock();
    (1..=64)
        .filter(|&s| {
            t.handler[s as usize] == SIG_DFL
                && !matches!(
                    cfmt::sigtab::default_action(s),
                    Action::Ignore | Action::Continue
                )
        })
        .fold(0, |set, s| set | bit(s))
}

/// The mask of a call that waits under one of its own, and what was there: [`mask_after_wait`] puts it back.
pub struct WaitMask {
    old: u64,
    temp: u64,
    was: u64,
    /// `under_mask` and `under_at` of the wait around this one.
    under: (u64, u32),
}

/// Block exactly `mask` for a call that waits (`sigsuspend`, `ppoll` and the like). **The server is never told of less than the mask that
/// comes back**: it is told what either blocks, so that putting the old one back can leave it holding too much (it then sends the program
/// what it would have acted on, and the program acts) and never too little. So a call that only lets signals in tells it nothing, and one that
/// blocks more, which it cannot be told of, is refused (`ENOMEM`) with the mask as it was.
pub fn mask_for_wait(mask: u64) -> Result<WaitMask, c_int> {
    let me = me();
    let old = me.mask.load(Ordering::SeqCst);
    let temp = mask & !(bit(SIGKILL) | bit(SIGSTOP));
    // (a signal let in whose default acts is held by the server while this waits, and sent: someone must read that)
    let server = crate::pids::conn() != 0 && !crate::spawn::in_vfork_child();
    if server && old & !temp & default_acts() != 0 {
        crate::sigthread::need(false).map_err(|_| 12)?;
    }
    let was = me.masked_was.fetch_or(old, Ordering::SeqCst);
    if was == 0 {
        me.masked_at.store(
            me.frames.load(Ordering::Relaxed) + me.nest.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
    let under = (
        me.under_mask.load(Ordering::Relaxed),
        me.under_at.load(Ordering::Relaxed),
    );
    me.under_mask.store(old, Ordering::Relaxed);
    me.under_at.store(
        me.frames.load(Ordering::Relaxed) + me.nest.load(Ordering::Relaxed) + 1,
        Ordering::Relaxed,
    );
    me.mask.store(temp, Ordering::SeqCst);
    crate::sigsend::masks_changed(old);
    let held = WaitMask {
        old,
        temp,
        was,
        under,
    };
    if recount(me) && !crate::pids::publish() {
        mask_after_wait(held);
        return Err(12);
    }
    if old & !temp != 0 {
        crate::reactor::check();
    }
    Ok(held)
}

/// Put back the mask [`mask_for_wait`] found. The errno of the call the mask was for stays.
pub fn mask_after_wait(held: WaitMask) {
    let e = errno::get();
    let me = me();
    // (the mask found, unless a handler's context changed what is to be put back)
    let level = me.frames.load(Ordering::Relaxed) + me.nest.load(Ordering::Relaxed);
    let old = if me.under_at.load(Ordering::Relaxed) == level + 1 {
        me.under_mask.load(Ordering::Relaxed)
    } else {
        held.old
    };
    me.under_mask.store(held.under.0, Ordering::Relaxed);
    me.under_at.store(held.under.1, Ordering::Relaxed);
    me.mask.store(old, Ordering::SeqCst);
    me.masked_was.store(held.was, Ordering::SeqCst);
    crate::sigsend::masks_changed(held.temp);
    mask_changed();
    if held.temp & !old != 0 {
        crate::reactor::check();
    }
    errno::set(e);
}

impl Delivered {
    /// A handler with `flags` ran.
    fn note(&mut self, flags: c_int) {
        self.ran = true;
        if flags & SA_RESTART == 0 {
            self.restart = false;
        }
    }
}

/// What `deliver` did.
pub struct Delivered {
    /// At least one handler ran.
    pub ran: bool,
    /// Every handler that ran was installed with `SA_RESTART`.
    pub restart: bool,
}

pub(crate) fn terminate(sig: c_int) -> ! {
    rt::sys::exit(SIGNALED_BASE - sig)
}

/// Run the handlers of the pending signals that are not blocked (lowest number first), apply default actions, and say whether
/// a handler ran. Called with no lock held.
pub fn deliver() -> Delivered {
    deliver_from(true, false)
}

/// [`deliver`] for a call that only returns after it (`raise`, an unblocking `sigprocmask`): the handlers run as its own entry is left, where
/// code that one of them sent elsewhere can come back to.
pub(crate) fn deliver_as_left() {
    match me().depth.load(Ordering::Relaxed) {
        0 => {
            deliver_from(true, true);
        }
        // (the look alone; `leaving` runs what it found)
        1 => {
            due();
        }
        _ => {
            deliver();
        }
    }
}

/// Look for signals as `deliver` does and run nothing: whether one is pending and not blocked.
pub(crate) fn due() -> bool {
    let me = me();
    let _depth = Depth::raise();
    // (the look, as `deliver_pass`: clear, then read. The caller looks for a cancellation after this)
    waitcore::sigpoke::clear(&me.poke, &me.used_up);
    crate::reactor::look();
    if me.held.load(Ordering::Relaxed) == 0 {
        crate::reactor::catch_up();
    }
    pending() & !me.mask.load(Ordering::Relaxed) != 0
}

/// [`due`] by a path that goes on inside the library: what it found stays posted, so that no sleep of the same entry begins over it.
pub(crate) fn owed() {
    if due() {
        me().poke.swap(1, Ordering::SeqCst);
    }
}

/// Whether the calling thread holds a lock of the library's, under which no handler runs.
pub(crate) fn lock_held() -> bool {
    me().held.load(Ordering::Relaxed) != 0
}

/// The signals that have a handler.
fn caught(t: &Table) -> u64 {
    (1..=64)
        .filter(|&s| t.handler[s as usize] > SIG_IGN)
        .fold(0, |m, s| m | bit(s))
}

/// [`deliver`]; without `look` the port is not looked at first (the caller's wait just did). With a library lock held no handler runs: the answer
/// says what the handlers that are due would make of the call, and they run as the outermost entry is left. `at_end`: the caller has nothing
/// left to do but return, so a handler with a context runs with nothing of this delivery outstanding.
fn deliver_from(mut look: bool, at_end: bool) -> Delivered {
    let mut out = Delivered {
        ran: false,
        restart: true,
    };
    let me = me();
    // (entered from inside an entry, whose frames are above: a handler run here ends nothing of them)
    let inner = me.depth.load(Ordering::Relaxed) > 0;
    loop {
        // (a signal that comes before a frame's handler has started, over a wait, is one of that wait)
        let at_end = at_end && !inner && me.arriving.load(Ordering::SeqCst) == 0;
        let left = match deliver_pass(look, inner, at_end, &mut out) {
            Pass::Done(left) => left,
            Pass::Run(c, depth) => {
                let mut depth = Some(depth);
                crate::sigctx::with_capture(&mut |capture| {
                    run_caught(&c, Some(capture), depth.take(), None)
                });
                // (and a handler's changed `pc` that came back here: the delivery goes on)
                out.note(c.flags);
                look = true;
                continue;
            }
        };
        // (what was sent after the pass's last look, while its depth was still raised: the stop for it found a thread inside the library and resumed
        // it, so nobody else delivers it. An inner one leaves that to the entry around it)
        if inner || pending() & !me.mask.load(Ordering::Relaxed) & !left == 0 {
            return out;
        }
        look = false;
    }
}

/// What [`deliver_pass`] did.
enum Pass {
    /// Ran what it could; these it saw and left (a kept call's limit, or all of them under a lock).
    Done(u64),
    /// A signal taken at a call's end whose handler has a context: it is run outside the pass, which leaves it the depth.
    Run(Caught, Depth),
}

/// One pass of [`deliver_from`], inside the library.
fn deliver_pass(mut look: bool, inner: bool, at_end: bool, out: &mut Delivered) -> Pass {
    let me = me();
    let depth = Depth::raise();
    // (the look: what is posted from here on finds the word set, and the next sleep does not begin)
    waitcore::sigpoke::clear(&me.poke, &me.used_up);
    loop {
        // (with no process server, what the children have done is looked at here; with one, the signal thread hears it)
        if look {
            crate::reactor::look();
        }
        look = true;
        if me.held.load(Ordering::Relaxed) == 0 {
            crate::reactor::catch_up();
        }
        let mask = me.mask.load(Ordering::Relaxed);
        if pending() & !mask == 0 {
            if !inner && out.ran {
                test_gap(&LEAVE_GAP_OF);
            }
            return Pass::Done(0);
        }
        if me.held.load(Ordering::Relaxed) != 0 {
            let t = TABLE.lock();
            let open = t.open(me.pending.load(Ordering::SeqCst), mask);
            for s in (1..=64).filter(|&s| open & bit(s) != 0) {
                if t.handler[s as usize] > SIG_IGN {
                    out.ran = true;
                    out.restart &= t.flags[s as usize] & SA_RESTART != 0;
                }
            }
            if out.ran {
                me.ran
                    .fetch_or(if out.restart { 1 } else { 3 }, Ordering::Relaxed);
            }
            return Pass::Done(u64::MAX);
        }
        // (what is pending and stays so: what is sent after the lock is let go is not among it)
        let seen;
        let taken = {
            let mut t = TABLE.lock();
            // (a thread with four calls parked runs no more handlers until one ends, so that none of them is abandoned: OD454)
            let excluded = if me.nparked.load(Ordering::Relaxed) as usize >= PARKED {
                caught(&t)
            } else {
                0
            };
            let mine = me.pending.load(Ordering::SeqCst);
            let (mut own, mut blocked) = (mine, mask | excluded);
            let ready = t.take_ready(&mut own, &mut blocked, SA_NODEFER, SA_RESETHAND);
            me.pending.fetch_and(!(mine & !own), Ordering::SeqCst);
            // (a timer's signal is being taken: what gathered meanwhile is its overrun, and it may raise the signal again. Under the same hold)
            let taken = ready.map(|r| {
                let from = (mine & !own & bit(r.sig) != 0).then(crate::thread::my_tid);
                let got = instance(&mut t, r.sig, from, me);
                (r, blocked, got)
            });
            seen = t.pending | me.pending.load(Ordering::SeqCst);
            taken
        };
        let Some((
            cfmt::sigtab::Ready {
                sig,
                handler: h,
                flags,
                old_blocked: _,
            },
            blocked,
            got,
        )) = taken
        else {
            return Pass::Done(seen & !mask);
        };
        if flags & SA_RESETHAND != 0 {
            child_sets(sig); // (a `vfork` child that took it has reset the disposition)
                             // (it is not caught any more, from before the handler runs)
            if !crate::pids::publish() {
                OWED.store(true, Ordering::Release);
            }
        }
        if sig == SIGSTOP {
            // SIGSTOP cannot be caught, blocked or ignored (a blocked one never gets here: `take_ready` leaves it pending)
            crate::spawn::stop_self(SIGSTOP);
            continue;
        }
        match h {
            SIG_IGN => {}
            SIG_DFL => {
                // POSIX's table of default actions (`cfmt::sigtab::default_action`): ending a program, or stopping it (the shell
                // that holds its handle suspends it, SIG2); continuing needs nothing, the resume comes from outside.
                use cfmt::sigtab::Action;
                match cfmt::sigtab::default_action(sig) {
                    Action::Terminate | Action::Abort => terminate(sig),
                    Action::Stop => crate::spawn::stop_self(sig),
                    Action::Ignore | Action::Continue => {}
                }
            }
            f => {
                let handler = Caught {
                    sig,
                    handler: f,
                    flags,
                    got,
                    mask,
                    blocked,
                    seen,
                    inner,
                };
                if flags & SA_SIGINFO == 0 {
                    run_caught(&handler, None, None, None);
                } else if at_end {
                    return Pass::Run(handler, depth);
                } else {
                    // (set if the handler left this call for good: coming back into it is then the end)
                    let left = Cell::new(false);
                    crate::sigctx::with_capture(&mut |capture| {
                        run_caught(&handler, Some(capture), None, Some(&left))
                    });
                    if left.get() {
                        crate::sigctx::came_back();
                    }
                }
                out.note(flags);
            }
        }
    }
}

/// A signal that has been taken and is to run its handler.
struct Caught {
    sig: c_int,
    handler: usize,
    flags: c_int,
    got: Instance,
    /// The thread's mask before, and while the handler runs.
    mask: u64,
    blocked: u64,
    /// The signals the delivery saw and leaves for later.
    seen: u64,
    inner: bool,
}

/// Run the handler of `c`, with a context if `capture` holds the registers. All that the library has to do with the delivery is done when
/// this returns or goes elsewhere. `depth`: the delivery's, at a call's end, given up here; `left`: in a wait, where a changed `pc` says so.
/// True: the capture's general registers are to be loaded.
fn run_caught(
    c: &Caught,
    capture: Option<*mut u8>,
    depth: Option<Depth>,
    left: Option<&Cell<bool>>,
) -> bool {
    let me = me();
    let Caught {
        sig,
        handler: f,
        flags,
        ref got,
        mask,
        blocked,
        seen,
        inner,
    } = *c;
    // (a wait for a child that this thread is inside is not looking while the handler runs: what it was woken for is another's)
    crate::spawn::abandon_waits();
    // (in a wait under a mask of its own, the mask the context says is the one the wait puts back)
    let level = level(me);
    let waiting = me.under_at.load(Ordering::Relaxed) == level + 1;
    let put_back = if waiting {
        me.under_mask.load(Ordering::Relaxed)
    } else {
        mask
    };
    me.mask.store(blocked, Ordering::SeqCst);
    crate::sigsend::masks_changed(mask);
    mask_changed();
    // (the handler's own waits are not the interrupted function's cancellation points, and its calls end nothing of that function's)
    let of_call = crate::cancel::POINT | crate::cancel::ACTING | crate::cancel::MOVED;
    let point = me.cancel.fetch_and(!of_call, Ordering::SeqCst) & of_call;
    // (what the handlers before it made of the call, whatever this one does inside: a wait of its own clears the marks)
    let heard = me.ran.load(Ordering::Relaxed);
    // (no asynchronous cancellation acts in the handler over a call's frames: it waits for them to be left)
    let calling = me.calling.load(Ordering::SeqCst);
    if inner {
        me.calling.store(1, Ordering::SeqCst);
    }
    // (the handler is the program's code: depth 0, and what it calls is an entry of its own)
    me.nest.fetch_add(1, Ordering::Relaxed);
    let in_call = me.in_call.swap(0, Ordering::SeqCst);
    let arriving = me.arriving.swap(0, Ordering::SeqCst);
    let mut base = me.handler_base.load(Ordering::Relaxed);
    // (no cancellation point's mark is in force in a handler the thread runs itself)
    me.handler_base
        .store(under_handler(me, false), Ordering::Relaxed);
    let mut said = put_back;
    let (mut changed, mut jumps) = (false, false);
    let mut frame = None;
    callback_after(seen, || match capture {
        Some(capture) => {
            let stacks = handler_stacks(flags);
            let info = crate::sigthread::info_of(sig, got);
            let after = crate::sigctx::call(capture, f, &info, put_back, &stacks);
            said = after.context.sigmask;
            (changed, jumps) = (after.changed, after.jumps);
            // (in a wait, another delivery's context with the same `pc` leaves this one too)
            jumps |= left.is_some() && after.switched;
            // (checked as `sigaltstack` checks it; a bad one is ignored, as on Linux)
            set_alternate(
                me,
                after.context.stack_sp as usize,
                after.context.stack_size as usize,
                after.context.stack_flags,
            );
            frame = Some((capture, info, after.context));
        }
        None => {
            // SAFETY: a function pointer the program registered with `signal` or `sigaction`.
            let f: extern "C" fn(c_int) = unsafe { core::mem::transmute(f) };
            // (the rounding mode and the flags are the interrupted code's, as after a handler on Linux)
            let rounding = fcsr();
            match alternate_stack(flags) {
                Some(top) => on_stack(top, &mut || f(sig)),
                None => f(sig),
            }
            set_fcsr(rounding);
        }
    });
    me.nest.fetch_sub(1, Ordering::Relaxed);
    me.handler_base.store(base, Ordering::Relaxed);
    me.in_call.store(in_call, Ordering::SeqCst);
    me.arriving.store(arriving, Ordering::SeqCst);
    me.calling.store(calling, Ordering::SeqCst);
    // (what the handler's own calls left is not the interrupted function's)
    me.cancel.fetch_and(!of_call, Ordering::SeqCst);
    me.cancel.fetch_or(point, Ordering::SeqCst);
    // (what the context says is what is put back: now, or as the wait under its own mask ends)
    said &= !(bit(SIGKILL) | bit(SIGSTOP));
    // (a jump out of a wait leaves it for good: what the context says is in force at once)
    let now = if waiting && !jumps {
        me.under_mask.store(said, Ordering::Relaxed);
        // (a jump back into this handler out of a wait inside it has let go of this wait's record)
        me.under_at.store(level + 1, Ordering::Relaxed);
        mask
    } else {
        said
    };
    me.mask.store(now, Ordering::SeqCst);
    crate::sigsend::masks_changed(blocked);
    mask_changed();
    // (what the context unblocked may be at the server's connection)
    if mask & !now != 0 {
        crate::reactor::check();
    }
    me.handled.fetch_add(1, Ordering::Relaxed);
    me.ran.store(
        heard | if flags & SA_RESTART == 0 { 3 } else { 1 },
        Ordering::Relaxed,
    );
    let Some((capture, info, mut context)) = frame.filter(|_| jumps) else {
        drop(depth);
        return changed;
    };
    // (the changed `pc` is gone to by the signal thread, which writes every register; without it there is no way there)
    let ready = !crate::spawn::in_vfork_child() && crate::sigthread::can_return();
    if !ready {
        // (a `vfork` child alone ends, with `SIGSEGV`: its parent resumes, with the state it had at `vfork` put back)
        crate::spawn::vfork_child_exit(SIGNALED_BASE - 11);
        terminate(11); // (SIGSEGV)
    }
    // (a frame whose handler had not started, over a wait, is left with it)
    if arriving != 0 {
        me.arriving.store(0, Ordering::SeqCst);
        if let Some(under) = crate::sigthread::leave_arriving(arriving) {
            me.handler_base.store(under, Ordering::Relaxed);
            base = under;
        }
    }
    if let Some(left) = left {
        left.set(true);
        left_by_context();
    } else {
        // (the call that ends here is not where the thread goes: the mark left is that of what lies under)
        unmark(me, base);
    }
    // (the return through the signal thread delivers what has a handler; what ends the program by default is acted on here)
    end_if_due(now);
    context.sigmask = now;
    // (the trailer's depth, 0, is what the thread goes on with: at a call's end the delivery's is still raised here, and the return
    // writes over it)
    // (counted as a frame of the signal thread's is: its return takes the count back)
    me.frames.fetch_add(1, Ordering::Relaxed);
    let trailer = sigframe::Trailer {
        library: crate::forkframes::here(),
        depth: 0,
        ran: me.ran.load(Ordering::Relaxed),
        effect: 0,
        call: 0,
        base: me.handler_base.load(Ordering::Relaxed),
        pc: 0,
        arriving: 0,
    };
    crate::sigctx::leave_for(capture, &info, &context, &trailer)
}

/// A handler in a wait changed the `pc`, which leaves that call for good: what `siglongjmp` to the program's own code would leave behind is
/// let go.
fn left_by_context() {
    let me = me();
    let frames = me.frames.load(Ordering::Relaxed);
    let nest = me.nest.load(Ordering::Relaxed);
    // (what is under a handler that is not left stays: its parked calls, and the frames of the call it interrupted)
    let base = me.handler_base.load(Ordering::Relaxed);
    let parked = (base & 0xff).min(me.nparked.load(Ordering::Relaxed));
    let mut env: crate::setjmp::JmpBuf = [0; crate::setjmp::JMP_BUF_WORDS];
    env[PARKED_WORD] = u64::from(parked) | u64::from(base) << 16 | u64::from(frames) << 32;
    // (the cancellation point of a call under an outer handler stays; the mask is as the context said. Depth 1 and not 0: no other signal is delivered before the changed
    // `pc` is gone to, where the return delivers the next one, so that what its handler's context says is not written over)
    env[DEPTH_WORD] = 1
        | u64::from(base >> 8 & 1) << 32
        | u64::from(base & UNDER_POINT != 0) << 33
        | u64::from(nest) << 34;
    __os_longjmp_mark(env.as_ptr());
}

/// A pending signal that `mask` lets in, neither caught nor ignored, and whose default ends the program, ends it.
fn end_if_due(mask: u64) {
    use cfmt::sigtab::Action;
    let open = pending() & !mask;
    if open == 0 {
        return;
    }
    let due = {
        let t = TABLE.lock();
        (1..=64).find(|&s| {
            open & bit(s) != 0
                && t.handler[s as usize] == SIG_DFL
                && matches!(
                    cfmt::sigtab::default_action(s),
                    Action::Terminate | Action::Abort
                )
        })
    };
    if let Some(sig) = due {
        terminate(sig);
    }
}

fn fcsr() -> usize {
    let v: usize;
    // SAFETY: a read of the floating-point control and status register.
    unsafe { core::arch::asm!("frcsr {}", out(reg) v, options(nomem, nostack)) };
    v
}

fn set_fcsr(v: usize) {
    // SAFETY: a value `fcsr` gave.
    unsafe { core::arch::asm!("fscsr {}", in(reg) v, options(nomem, nostack)) };
}

/// Where a handler with `flags` is to run, and its frame.
fn handler_stacks(flags: c_int) -> crate::sigctx::Stacks {
    let me = me();
    crate::sigctx::Stacks {
        ss: me.altstack_sp.load(Ordering::Relaxed),
        size: me.altstack_size.load(Ordering::Relaxed),
        switch: alternate_stack(flags).is_some(),
        on: on_alternate(stack_pointer()),
    }
}

/// For `sigctx`: nothing of the library's runs on this thread again.
pub(crate) fn hold_for_exit() {
    core::mem::forget(Depth::raise());
}

// ---- the alternate stack ----

fn stack_pointer() -> usize {
    let sp: usize;
    // SAFETY: a read of a register.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack)) };
    sp
}

/// Whether `sp` is on the calling thread's alternate stack.
fn on_alternate(sp: usize) -> bool {
    let me = me();
    let (ss, size) = (
        me.altstack_sp.load(Ordering::Relaxed),
        me.altstack_size.load(Ordering::Relaxed),
    );
    size != 0 && sp > ss && sp - ss <= size
}

/// Why `sigaltstack` would refuse this stack, if it would. The least size holds the frame, which grows with the vector registers, and leaves
/// the handler 2 KiB.
fn refused_alternate(sp: usize, size: usize, flags: c_int) -> Option<c_int> {
    if flags & !(SS_DISABLE | SS_ONSTACK) != 0 || flags == SS_DISABLE | SS_ONSTACK {
        return Some(22); // EINVAL
    }
    let least = MINSIGSTKSZ.max(sigframe::frame_size(crate::sigthread::vlenb()) + 2048);
    if flags & SS_DISABLE == 0 && (size < least || sp.checked_add(size).is_none()) {
        return Some(12); // ENOMEM
    }
    None
}

/// Make `t`'s alternate stack what a handler's `ucontext` says, if `sigaltstack` would take it.
pub(crate) fn set_alternate(t: &SignalState, sp: usize, size: usize, flags: c_int) {
    if refused_alternate(sp, size, flags).is_some() {
        return;
    }
    let off = flags & SS_DISABLE != 0;
    t.altstack_sp
        .store(if off { 0 } else { sp }, Ordering::Relaxed);
    t.altstack_size
        .store(if off { 0 } else { size }, Ordering::Relaxed);
}

/// The top of the stack a handler with `flags` is to switch to, if it is to.
fn alternate_stack(flags: c_int) -> Option<usize> {
    let me = me();
    let size = me.altstack_size.load(Ordering::Relaxed);
    if flags & SA_ONSTACK == 0 || size == 0 || on_alternate(stack_pointer()) {
        return None;
    }
    Some((me.altstack_sp.load(Ordering::Relaxed) + size) & !15)
}

extern "C" {
    fn __os_call_on(
        top: usize,
        f: extern "C" fn(*mut core::ffi::c_void),
        arg: *mut core::ffi::c_void,
    );
}

// `__os_call_on(top, f, arg)`: `f(arg)` with `sp` at `top`; a `longjmp` out of it leaves the stack as it leaves any.
core::arch::global_asm!(
    ".globl __os_call_on",
    "__os_call_on:",
    "  addi a0, a0, -16",
    "  sd ra, 0(a0)",
    "  sd sp, 8(a0)",
    "  mv sp, a0",
    "  mv a0, a2",
    "  jalr a1",
    "  ld ra, 0(sp)",
    "  ld sp, 8(sp)",
    "  ret",
);

fn on_stack(top: usize, f: &mut dyn FnMut()) {
    extern "C" fn run(arg: *mut core::ffi::c_void) {
        // SAFETY: the pointer `on_stack` made of its own local.
        let f = unsafe { &mut *arg.cast::<&mut dyn FnMut()>() };
        f();
    }
    let mut f = f;
    // SAFETY: the program gave `top` as the top of memory for its handlers; `f` outlives the call.
    unsafe { __os_call_on(top, run, core::ptr::from_mut(&mut f).cast()) };
}

/// `stack_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StackT {
    sp: usize,
    flags: c_int,
    size: usize,
}

#[no_mangle]
pub unsafe extern "C" fn sigaltstack(new: *const StackT, old: *mut StackT) -> c_int {
    let _entry = crate::sig::enter();
    let me = me();
    // (the program's memory is read and written with no lock held)
    let new = if new.is_null() { None } else { Some(*new) };
    let on = on_alternate(stack_pointer());
    let (ss, size) = (
        me.altstack_sp.load(Ordering::Relaxed),
        me.altstack_size.load(Ordering::Relaxed),
    );
    let was = StackT {
        sp: ss,
        flags: if size == 0 {
            SS_DISABLE
        } else if on {
            SS_ONSTACK
        } else {
            0
        },
        size,
    };
    if let Some(n) = new {
        let fail = if on {
            Some(1) // EPERM
        } else {
            refused_alternate(n.sp, n.size, n.flags)
        };
        if let Some(e) = fail {
            errno::set(e);
            return -1;
        }
        if n.flags & SS_DISABLE != 0 {
            me.altstack_size.store(0, Ordering::Relaxed);
            me.altstack_sp.store(0, Ordering::Relaxed);
        } else {
            if let Err(e) = crate::sigthread::need(false) {
                errno::set(e);
                return -1;
            }
            me.altstack_sp.store(n.sp, Ordering::Relaxed);
            me.altstack_size.store(n.size, Ordering::Relaxed);
        }
    }
    if !old.is_null() {
        *old = was;
    }
    0
}

/// The signal thread a disposition needs, before the table says so: `sig` is to be caught by `handler`.
fn needs_thread(sig: c_int, handler: Handler) -> Result<(), c_int> {
    if handler > SIG_IGN {
        crate::sigthread::need(matches!(sig, 4 | 5 | 7 | 8 | 11))?;
        if sig == 14 {
            crate::ptimer::need_alarm()?;
        }
    }
    Ok(())
}

const SIGCHLD: c_int = 17;

/// A child ended. False when it is not to be kept for `waitpid` (POSIX): `SIGCHLD` is ignored (no signal either) or has `SA_NOCLDWAIT`
/// (the signal is still raised, as Linux raises it).
pub fn child_ended(from: Sender) -> bool {
    let (handler, flags) = sigchld_action();
    if handler != SIG_IGN {
        post_from(SIGCHLD, from); // (its default is to do nothing; hush's `wait` and `sigsuspend` callers wait for it)
    }
    handler != SIG_IGN && flags & SA_NOCLDWAIT == 0
}

/// A child stopped or went on.
pub fn child_stopped_or_continued(from: Sender) {
    if sigchld_action().1 & SA_NOCLDSTOP == 0 {
        post_from(SIGCHLD, from);
    }
}

/// Whether `sig` has a handler.
pub(crate) fn has_handler(sig: c_int) -> bool {
    TABLE.lock().handler[sig as usize] > SIG_IGN
}

/// The process's handler and flags for `SIGCHLD`: the parent's, not those a `vfork` child has set on its way to `exec`.
fn sigchld_action() -> (usize, c_int) {
    let s = SIGCHLD as usize;
    if CHILD_SET.load(Ordering::Acquire) & bit(SIGCHLD) != 0 {
        if let Some(saved) = VFORK_SAVED.lock().as_ref() {
            return (saved.handler[s], saved.flags[s]);
        }
    }
    let t = TABLE.lock();
    (t.handler[s], t.flags[s])
}

/// How a wait ended.
#[allow(dead_code)]
pub enum Wait {
    /// The `i`th object had one of its signals.
    Ready(usize),
    Timeout,
    /// A handler ran: the call returns `EINTR`.
    Interrupted,
    /// There is no room to wait for these objects and the process's signals at once: the call fails with `ENOMEM`.
    NoRoom,
}

/// Wait until one of `items` (object, signal mask) is ready, `deadline` (absolute ms; `u64::MAX` for never) passes, or a
/// signal's handler has run. With `restart`, a handler installed with `SA_RESTART` does not end the wait.
pub fn wait_any(items: &[(u64, u32)], deadline: u64, restart: bool) -> Wait {
    wait_from(None, items, &[], None, deadline, restart, false, None)
}

/// [`wait_any`] on something that is the calling process's alone (a wait's own reply channel), begun when [`crate::poll::forks`] said
/// `born`: a handler that `fork`ed ends the wait in the child, `Interrupted` without `SA_RESTART` and `Timeout` with it.
pub(crate) fn wait_own(items: &[(u64, u32)], born: u64) -> Wait {
    wait_from(None, items, &[], None, u64::MAX, true, false, Some(born))
}

/// [`wait_any`] for a read of a signalfd over `mask`: also over (`Ready`) once a signal of the mask is pending for the calling thread alone,
/// which nothing that can be slept on says (a handler that runs here may send it).
pub fn wait_signalfd(items: &[(u64, u32)], mask: &AtomicU64) -> Wait {
    wait_from(None, items, &[], Some(mask), u64::MAX, true, false, None)
}

/// [`wait_any`], where item `i` waits for READABLE as **`bytes[i]` queued bytes** (D32; 0 or past the end of `bytes`: the object's own READABLE). The count is carried by the
/// wait (`object_wait_bytes`, or the port binding the wait makes), never written to the object, so a thread that is killed or leaves by `siglongjmp` in the wait leaves nothing.
pub fn wait_any_bytes(items: &[(u64, u32)], bytes: &[u64], deadline: u64, restart: bool) -> Wait {
    wait_from(None, items, bytes, None, deadline, restart, false, None)
}

/// Wait until the word is no longer what it was (read before the caller looked at what it waits for): then `Wait::Ready(0)`. Otherwise as
/// [`wait_any`].
pub fn wait_change(change: (&AtomicU32, u32), deadline: u64, restart: bool) -> Wait {
    wait_from(Some(change), &[], &[], None, deadline, restart, false, None)
}

/// [`wait_change`] for a wait that no signal's poke ends (`sigwait`: the signal it waits for is blocked): a change this process records must be heard
/// whatever the sleep is on.
fn wait_change_local(change: (&AtomicU32, u32), deadline: u64) -> Wait {
    wait_from(Some(change), &[], &[], None, deadline, false, true, None)
}

/// The sleeps a blocking call of this process went to (a wait that found its condition ready is not one), and the objects they named: what a test reads with `__os_sleeps` and
/// `__os_sleep_objects` to say that a read of a stream waits on **one** object (SC3: the end's own signals, with no second object for a flag).
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEEP_OBJECTS: AtomicU64 = AtomicU64::new(0);

/// The number of sleeps this process has gone to since it started.
#[no_mangle]
pub extern "C" fn __os_sleeps() -> u64 {
    SLEEPS.load(Ordering::Relaxed)
}

/// The number of objects those sleeps named, in all.
#[no_mangle]
pub extern "C" fn __os_sleep_objects() -> u64 {
    SLEEP_OBJECTS.load(Ordering::Relaxed)
}

/// Run `f`, between a look for signals and the sleep that follows it: `f` may call a server, and such a call uses up the word the sleep
/// looks at, which is then said again (`waitcore::sigpoke::keeping`).
pub(crate) fn keeping_the_word<R>(f: impl FnOnce() -> R) -> R {
    let me = me();
    waitcore::sigpoke::keeping(&me.poke, &me.used_up, f)
}

/// The handlers the calling thread has run from deliveries of its own, so far: a wait compares it around what may run one.
pub(crate) fn handled() -> u32 {
    me().handled.load(Ordering::Relaxed)
}

/// The server holds a signal and the ask for it is refused for want of memory: a call that would sleep while the program waits for
/// signals (a handler, a signalfd) answers `ENOMEM`, as nothing else makes it hear. Asks again first.
pub(crate) fn cannot_hear() -> bool {
    // (a test's hook: an ask was refused, as far as this look can tell)
    if WORD_GAP_OF.load(Ordering::Relaxed) == me() as *const SignalState as usize {
        crate::reactor::pretend_refused();
    }
    let deaf = || crate::reactor::refused() || crate::reactor::unacked();
    if !deaf() {
        return false;
    }
    keeping_the_word(|| {
        test_gap(&WORD_GAP_OF);
        crate::reactor::check();
    });
    deaf() && waits_for_signals(&TABLE.lock())
}

fn waits_for_signals(t: &Held<'_>) -> bool {
    caught(t) != 0 || !t.state.signalfds.is_empty()
}

/// An ask has just been refused: every thread asleep looks, and finds that it cannot hear ([`cannot_hear`]).
pub(crate) fn rouse() {
    let mut t = TABLE.lock();
    if waits_for_signals(&t) {
        crate::sigsend::rouse(&mut t);
    }
}

#[allow(clippy::too_many_arguments)] // (each a way a wait differs; its five callers are the functions above)
fn wait_from(
    change: Option<(&AtomicU32, u32)>,
    items: &[(u64, u32)],
    bytes: &[u64],
    own: Option<&AtomicU64>,
    deadline: u64,
    restart: bool,
    local: bool,
    born: Option<u64>,
) -> Wait {
    let mut looked = false;
    loop {
        let d = deliver_from(!looked, false);
        looked = false;
        if d.ran {
            let call = if restart {
                Call::Restartable
            } else {
                Call::Never
            };
            let ran = if d.restart {
                Ran::Restart
            } else {
                Ran::NoRestart
            };
            if step(Answer::Wait, call, ran) == Step::Eintr {
                return Wait::Interrupted;
            }
            if born.is_some_and(|b| b != crate::poll::forks()) {
                return Wait::Timeout;
            }
        }
        // (and the cancellation of this thread ends it, after the handlers)
        if crate::cancel::interrupts() {
            return Wait::Interrupted;
        }
        // (the set's mask is read again each time: another thread may have widened it)
        if own.is_some_and(|m| own_pending() & m.load(Ordering::SeqCst) != 0) {
            return Wait::Ready(0);
        }
        if change.is_some_and(|(word, seen)| word.load(Ordering::SeqCst) != seen) {
            return Wait::Ready(0);
        }
        // (a wall-clock deadline is turned again each time round: a step of the clock interrupts the sleep)
        let watch = crate::wallclock::watch(deadline);
        let until = watch.mono();
        if sys::clock_get() >= until {
            return Wait::Timeout;
        }
        if cannot_hear() {
            return Wait::NoRoom;
        }
        sleep_gap();
        SLEEPS.fetch_add(1, Ordering::Relaxed);
        SLEEP_OBJECTS.fetch_add(items.len() as u64, Ordering::Relaxed);
        // **Nothing but the object to hear** (SGN4, OD399 (1); SGN7): a signal interrupts this thread itself (the server applies a default
        // action with no thread of this process's, and a caught one is the signal thread's to hear), so the sleep is on the object alone, with no
        // shared state at all. What else there is to hear: what this thread reads off the server's connection itself (a signalfd's read with no
        // signal thread), and with no server, the children's handles.
        let reads = (own.is_some() || change.is_some()) && crate::reactor::reads_here();
        let children = crate::pids::conn() == 0
            && (CHILD_CAUGHT.load(Ordering::SeqCst) || change.is_some() || own.is_some())
            && crate::spawn::has_children();
        // (read once. With no other thread left, what the last one did before it ended is seen by a look made after this: it rang no
        // bell for a sleeper that had bound none, and nobody else is left to wake this one)
        let single = crate::thread::single_threaded();
        if change.is_some_and(|(word, seen)| word.load(Ordering::SeqCst) != seen) {
            return Wait::Ready(0);
        }
        match (change, items) {
            (None, []) if !reads && !children => {
                sys::futex_wait_c(poke(), poke(), 0, until, 0, 0);
            }
            (None, &[(h, m)]) if !reads && !children => {
                if let Some(w) = sleep_on(h, m, bytes.first().copied().unwrap_or(0), until) {
                    return w;
                }
            }
            // (a sleep on the connection does not hear the futex: a `sigwait` of a program with threads takes the arm below)
            (Some((word, seen)), []) if !children && !(local && reads && !single) => {
                crate::reactor::sleep(word, seen, until)
            }
            _ => match sleep_on_several(
                items,
                bytes,
                reads,
                children,
                change.filter(|_| local && !single),
                until,
            ) {
                Some(Wait::Ready(i)) => return Wait::Ready(i),
                Some(w) => return w,
                None => {}
            },
        }
    }
}

/// One sleep on several things at once: `items`, the server's connection (`reads`) and the children's handles (`children`), on a port
/// made for this wait. `Some`: the call is over (an item is ready, or there is no room); `None`: look again.
fn sleep_on_several(
    items: &[(u64, u32)],
    bytes: &[u64],
    reads: bool,
    children: bool,
    change: Option<(&AtomicU32, u32)>,
    until: u64,
) -> Option<Wait> {
    let made = sys::port_create();
    if made.status != 0 {
        return Some(Wait::NoRoom);
    }
    let port = made.a1 as u64;
    if change.is_some() {
        crate::reactor::deaf_begin();
    }
    let outcome = 'wait: {
        let room = |r: rt::Ret| !matches!(r.status(), Some(Status::NoMemory | Status::Quota));
        for (i, &(h, mask)) in items.iter().enumerate() {
            let need = bytes.get(i).copied().unwrap_or(0);
            let flags = rt::abi::port_flags::ONESHOT;
            let r = if need == 0 {
                sys::port_bind_flags(port, h, mask, i as u64, flags)
            } else {
                let cap = if need & waitcore::CAPPED != 0 {
                    rt::abi::port_flags::CAPPED
                } else {
                    0
                };
                sys::port_bind_bytes(port, h, mask, i as u64, flags | cap, need as u32)
            };
            if !room(r) {
                break 'wait Some(Wait::NoRoom);
            }
            if r.status != 0 {
                break 'wait Some(Wait::Ready(i)); // (the call finds what is wrong with it)
            }
        }
        let conn = crate::pids::conn();
        if reads && !room(sys::port_bind(port, conn, crate::reactor::HEARS, OTHER_KEY)) {
            break 'wait Some(Wait::NoRoom);
        }
        if children && !crate::spawn::bind_children(port, OTHER_KEY) {
            break 'wait Some(Wait::NoRoom);
        }
        if let Some((word, seen)) = change {
            // (bound, then the word read: a change from here on rings into the port)
            let Some(bell) = crate::reactor::bell() else {
                break 'wait Some(Wait::NoRoom);
            };
            // (a binding reports the bits already up as it is made: the last ring's is lowered first, or every wait returns at once.
            // What another waiter's binding has heard stays heard)
            sys::object_signal(bell, crate::reactor::BELL, 0);
            let flags = rt::abi::port_flags::EDGE;
            if sys::port_bind_flags(port, bell, crate::reactor::BELL, BELL_KEY, flags).status != 0 {
                break 'wait Some(Wait::NoRoom);
            }
            if word.load(Ordering::SeqCst) != seen {
                break 'wait None;
            }
        }
        let mut packet = [rt::PortPacket::default()];
        let r = sys::port_wait_many_c(poke(), port, &mut packet, until);
        if r.status != 0 {
            break 'wait None;
        }
        let key = packet[0].key;
        if key < items.len() as u64 {
            break 'wait Some(Wait::Ready(key as usize));
        }
        None
    };
    if change.is_some() {
        crate::reactor::deaf_end();
    }
    sys::handle_close(port);
    if reads {
        crate::reactor::drain();
    }
    if children {
        crate::spawn::scan_all();
    }
    outcome
}

/// The keys of what [`sleep_on_several`] binds beside the items.
const OTHER_KEY: u64 = 1 << 62;
/// The bell's: a port takes one binding a key, and the connection has `OTHER_KEY`.
const BELL_KEY: u64 = OTHER_KEY - 1;

/// Whether object `h` already shows `mask` for the count `need` (as [`wait_any_bytes`] reads it: `waitcore::CAPPED` caps it at the end's mark): one `object_wait_bytes` with a deadline
/// that has passed, which never sleeps. A call that finds its bytes pays this one system call, not a wait on the whole set of its objects.
pub(crate) fn probe_bytes(h: u64, mask: u32, need: u64) -> bool {
    let flags = if need & waitcore::CAPPED != 0 {
        rt::abi::wait_flags::CAPPED
    } else {
        0
    };
    sys::object_wait_bytes(h, mask, need as u32, flags, 0).status() == Some(Status::Ok)
}

/// A test's hook ([`set_sleep_gap`]): the thread, its flag and the milliseconds.
static GAP_OF: AtomicUsize = AtomicUsize::new(0);
static GAP_FLAG: AtomicUsize = AtomicUsize::new(0);
static GAP_MS: AtomicU64 = AtomicU64::new(0);

/// The same, after a delivery's last look, before the library is left ([`leave_gap`]).
static LEAVE_GAP_OF: AtomicUsize = AtomicUsize::new(0);

/// `sig` is made pending for the calling thread inside an entry, which is then left: the delivery this arms the pause of is an outermost one.
pub(crate) fn leave_gap(entered: *mut c_int, ms: u64, sig: c_int) {
    let _entry = enter();
    GAP_FLAG.store(entered as usize, Ordering::SeqCst);
    GAP_MS.store(ms, Ordering::SeqCst);
    LEAVE_GAP_OF.store(me() as *const SignalState as usize, Ordering::SeqCst);
    send_quiet(me(), sig);
}

/// The same, in [`cannot_hear`], inside [`keeping_the_word`] and before the ask.
static WORD_GAP_OF: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn set_word_gap(entered: *mut c_int, ms: u64) {
    GAP_FLAG.store(entered as usize, Ordering::SeqCst);
    GAP_MS.store(ms, Ordering::SeqCst);
    WORD_GAP_OF.store(me() as *const SignalState as usize, Ordering::SeqCst);
}

pub(crate) fn set_sleep_gap(entered: *mut c_int, ms: u64) {
    GAP_FLAG.store(entered as usize, Ordering::SeqCst);
    GAP_MS.store(ms, Ordering::SeqCst);
    GAP_OF.store(me() as *const SignalState as usize, Ordering::SeqCst);
}

/// Where the gap lies: after the look, before the sleep. The naps here are plain waits, which take an interrupt that comes: what was sent in the
/// gap is left to the poke word.
fn sleep_gap() {
    test_gap(&GAP_OF);
}

/// Sleep here if `of` names the calling thread, once.
fn test_gap(of: &AtomicUsize) {
    let mine = me() as *const SignalState as usize;
    if of
        .compare_exchange(mine, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let flag = GAP_FLAG.load(Ordering::SeqCst) as *mut c_int;
    // SAFETY: the hook's caller keeps it writable.
    unsafe { flag.write_volatile(1) };
    let until = sys::clock_get() + GAP_MS.load(Ordering::SeqCst);
    let never = core::sync::atomic::AtomicU32::new(0);
    while sys::clock_get() < until {
        sys::futex_wait(never.as_ptr(), 0, until);
    }
}

/// The address of the calling thread's poke word, for a sleep through a cancellable stub.
pub(crate) fn poke() -> *const u32 {
    me().poke.as_ptr()
}

/// Sleep on one object: `None` to look again (the deadline passed, or the sleep was interrupted).
fn sleep_on(h: u64, mask: u32, need: u64, until: u64) -> Option<Wait> {
    let r = if need == 0 {
        sys::object_wait_c(poke(), h, mask, until)
    } else {
        let flags = if need & waitcore::CAPPED != 0 {
            rt::abi::wait_flags::CAPPED
        } else {
            0
        };
        sys::object_wait_bytes_c(poke(), h, mask, need as u32, flags, until)
    };
    match r.status() {
        Some(Status::TimedOut | Status::Interrupted) => None,
        Some(Status::NoMemory | Status::Quota) => Some(Wait::NoRoom),
        // (ready, or a handle that cannot be waited on: the caller's own call then says what is wrong with it)
        _ => Some(Wait::Ready(0)),
    }
}

// ---- blocking stream I/O that signals can interrupt ----

const EAGAIN: c_int = 11;

/// The bytes a vector of `(address, length)` pairs names, or `None` if they do not fit in an `isize` (`EINVAL`, as `readv` has it).
pub(crate) fn iov_total(iov: &[[u64; 2]]) -> Option<usize> {
    let mut total: usize = 0;
    for v in iov {
        total = total.checked_add(usize::try_from(v[1]).ok()?)?;
    }
    (total <= isize::MAX as usize).then_some(total)
}

/// The part of `iov` that begins `skip` bytes in and is at most `max` bytes long, with no empty segment: what a call that the kernel limits to
/// `SOCKET_IO_MAX` is given, and what a call that is to go on after a short count is given. `Err(ENOMEM)` with no room to make it.
pub(crate) fn iov_window(
    iov: &[[u64; 2]],
    skip: usize,
    max: usize,
) -> Result<Vec<[u64; 2]>, c_int> {
    let mut out: Vec<[u64; 2]> = Vec::new();
    out.try_reserve(iov.len()).map_err(|_| 12)?;
    let (mut skip, mut room) = (skip as u64, max as u64);
    for v in iov {
        if room == 0 {
            break;
        }
        if skip >= v[1] {
            skip -= v[1];
            continue;
        }
        let take = (v[1] - skip).min(room);
        out.push([v[0] + skip, take]);
        room -= take;
        skip = 0;
    }
    Ok(out)
}

/// Read from a stream socket; `Ok(0)` is end of stream; `Err(errno)`. The flags of the description (`gate`, DSC3) are asked only when the kernel says nothing is
/// there: `O_NONBLOCK` makes that `EAGAIN`. With `pair` (a `socketpair`'s end) the wait is for the count the call needs (T410). A `SHUT_RD` of any holder is the kernel socket's (SC3): the
/// read takes what was queued and then ends, and a sleep ends by the end's WRITE_CLOSED.
pub fn stream_read(
    h: u64,
    buf: &mut [u8],
    gate: crate::descflags::Gate,
    pair: bool,
) -> Result<usize, c_int> {
    stream_readv(
        h,
        &[[buf.as_mut_ptr() as u64, buf.len() as u64]],
        false,
        false,
        gate,
        pair,
    )
}

/// One wait of a socketpair's reader: for READABLE (as `bytes` queued, D32; 0: the end's own), PEER_CLOSED or WRITE_CLOSED (the peer's `shutdown(SHUT_WR)` or a holder's own
/// `SHUT_RD`, SC3), with the program's deadline (`Err` is the errno the call fails with).
fn pair_wait(h: u64, deadline: u64, bytes: u64) -> Result<(), c_int> {
    let own = (h, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED);
    match wait_any_bytes(&[own], &[bytes], deadline, deadline == u64::MAX) {
        Wait::Interrupted => Err(EINTR),
        Wait::NoRoom => Err(12),
        Wait::Timeout => Err(EAGAIN),
        _ => Ok(()),
    }
}

/// [`stream_read`] into a vector (`socket_readv`, IPK3): one call moves at most `SOCKET_IO_MAX` bytes, the first that many of the vector. With `peek` (`MSG_PEEK`) the bytes are
/// copied and stay queued; a peek waits as a read does (for `SO_RCVLOWAT` bytes, T410), and with `waitall` (`MSG_PEEK | MSG_WAITALL`) for all of the vector.
pub fn stream_readv(
    h: u64,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    gate: crate::descflags::Gate,
    pair: bool,
) -> Result<usize, c_int> {
    use crate::descflags::NONBLOCK;
    let Some(total) = iov_total(iov) else {
        return Err(22);
    };
    if total == 0 {
        return Ok(0);
    }
    let window;
    let iov = if total > rt::abi::limits::SOCKET_IO_MAX {
        window = iov_window(iov, 0, rt::abi::limits::SOCKET_IO_MAX)?;
        &window[..]
    } else {
        iov
    };
    let flags = if peek {
        rt::abi::socket_read_flags::PEEK
    } else {
        0
    };
    let deadline = gate.rcv_deadline();
    // (T410: a blocking `recv` of a socket takes nothing before `min(SO_RCVLOWAT, len)` bytes are queued, or the stream has ended; `waitall` with a peek waits for all of
    // `total`. A pipe has no mark)
    // (a wait that ends in an error with bytes queued below the mark still takes them, as Linux's does: the error is told only if the read finds nothing)
    let mut late: Option<c_int> = None;
    if pair {
        // (a call for one byte reads first, and one that finds its count queued pays one probe: the description's flags, a system call when another process holds it, are asked only when
        // the call has to wait. Before SC3 the read shared the description first, which hid what a shared one costs)
        if let Err(e) = crate::lowat::wait_queued_first(
            total,
            peek && waitall,
            gate.may_wait(),
            &mut |n| probe_bytes(h, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED, n),
            &mut || gate.flags() & NONBLOCK == 0,
            &mut |n| pair_wait(h, deadline, n),
        ) {
            late = Some(e);
        }
    }
    loop {
        let r = sys::socket_xferv(h, false, iov, flags);
        match r.status() {
            Some(Status::Ok) => {
                if r.a1 != 0 && !peek {
                    crate::cancel::moved();
                }
                return Ok(r.a1);
            }
            Some(Status::PeerClosed) => return Ok(0),
            Some(Status::ShouldWait) => {
                if gate.flags() & NONBLOCK != 0 {
                    return Err(EAGAIN);
                }
                if let Some(e) = late {
                    return Err(e);
                }
                // (T410: the wait of a read that found nothing is for what this call needs, not for the end's whole mark)
                if pair {
                    match crate::lowat::wait_queued(
                        total,
                        peek && waitall,
                        &mut || true,
                        &mut |n| pair_wait(h, deadline, n),
                    ) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => return Err(e),
                    }
                }
                let own = (h, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED);
                match wait_any(&[own], deadline, deadline == u64::MAX) {
                    Wait::Interrupted => return Err(EINTR),
                    Wait::NoRoom => return Err(12),
                    // (the program's own `SO_RCVTIMEO` ran out)
                    Wait::Timeout => return Err(EAGAIN),
                    _ => {}
                }
            }
            // (a buffer that is not the caller's memory)
            Some(Status::InvalidArgs) => return Err(14),
            _ => return Err(5),
        }
    }
}

/// Write to a stream socket from a vector (`socket_writev`, IPK3), waiting for room: the number written, which is less than the total only if a signal's handler
/// interrupted after something was written (or, with `O_NONBLOCK` in the description's flags (`gate`, DSC3, asked only when there is no room), what did not fit is not waited for);
/// `Err(EPIPE)` for a closed stream, `Err(EINTR)` if nothing was written, `Err(EAGAIN)` for a nonblocking write that took nothing.
/// With `nosignal` (`MSG_NOSIGNAL`) a write that no one will read raises no `SIGPIPE`. A total of at most `PIPE_BUF` is queued whole or not at all (`ATOMIC`,
/// OD429), so it is never interleaved with another writer's. An end whose write side is shut, by its own `SHUT_WR` or by the peer's `SHUT_RD` (the kernel socket's state, SC3),
/// fails the write with `EPIPE`, before any byte is queued.
pub fn stream_writev(
    h: u64,
    iov: &[[u64; 2]],
    nosignal: bool,
    gate: crate::descflags::Gate,
) -> Result<usize, c_int> {
    stream_writev_rights(h, iov, nosignal, gate, &mut 0)
}

/// [`stream_writev`] that queues `*rights` (a handle, 0 for none: OD464) with the first bytes it writes, in the same `socket_writev` (one take of the pair's locks: the bytes and the
/// record, or neither). `*rights` is set to 0 once the kernel took the handle (the caller's no longer); a write that fails leaves it, and the caller closes it. A ring of rights that is
/// full is SHOULD_WAIT as a full queue is: a blocking call waits for WRITABLE, a non-blocking one is `EAGAIN` with nothing sent.
pub fn stream_writev_rights(
    h: u64,
    iov: &[[u64; 2]],
    nosignal: bool,
    gate: crate::descflags::Gate,
    rights: &mut u64,
) -> Result<usize, c_int> {
    let Some(total) = iov_total(iov) else {
        return Err(22);
    };
    let broken = |nosignal: bool| {
        if !nosignal {
            sigpipe();
        }
        Err(32)
    };
    // (a write of no bytes asks the kernel once: a shut write side or a gone peer is EPIPE for it too, as on Linux (SC3), and a live socket is 0)
    if total == 0 {
        return match sys::socket_write(h, [].as_ptr(), 0).status() {
            Some(Status::PeerClosed | Status::BadState) => broken(nosignal),
            _ => Ok(0),
        };
    }
    let deadline = gate.snd_deadline();
    let mut done = 0;
    while done < total {
        let n = (total - done).min(rt::abi::limits::SOCKET_IO_MAX);
        // (IPK2, OD429: a write of at most PIPE_BUF bytes is queued whole or not at all, so that it is never interleaved with another's, as POSIX says of a pipe)
        let flags = if done == 0 && n <= rt::abi::limits::PIPE_BUF {
            rt::abi::socket_write_flags::ATOMIC
        } else {
            0
        };
        let window;
        let part = if done == 0 && n == total {
            iov
        } else {
            match iov_window(iov, done, n) {
                Ok(w) => {
                    window = w;
                    &window[..]
                }
                Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            }
        };
        let r = if *rights != 0 {
            sys::socket_writev_rights(h, part, flags, *rights)
        } else {
            sys::socket_xferv(h, true, part, flags)
        };
        match r.status() {
            Some(Status::Ok) => {
                done += r.a1;
                if r.a1 != 0 {
                    crate::cancel::moved();
                }
                // (the record is queued with the bytes this call wrote: the handle is the socket's now)
                *rights = 0;
            }
            // (`BadState`: this end's write side is shut, by its own `shutdown(SHUT_WR)` (any holder's) or the peer's `SHUT_RD`: the kernel socket's state, SC3)
            Some(Status::PeerClosed | Status::BadState) => {
                // (what an earlier chunk queued, with its rights, is sent: the call says so)
                return if done > 0 { Ok(done) } else { broken(nosignal) };
            }
            Some(Status::ShouldWait) => {
                if gate.flags() & crate::descflags::NONBLOCK != 0 {
                    return if done > 0 { Ok(done) } else { Err(EAGAIN) };
                }
                // (WRITE_SHUT: this end's write side was shut while this waited for room, by any holder or by the peer's `SHUT_RD`: the room never comes, and the write ends with EPIPE)
                let mask = sg::WRITABLE | sg::PEER_CLOSED | sg::WRITE_SHUT;
                let e = match wait_any(&[(h, mask)], deadline, deadline == u64::MAX) {
                    Wait::Interrupted => EINTR,
                    Wait::NoRoom => 12,
                    Wait::Timeout => EAGAIN,
                    _ => continue,
                };
                return if done > 0 { Ok(done) } else { Err(e) };
            }
            // (a refusal for room fails at once, with what was written: no nap and look again, NR13. A socket write is never QUOTA now, IPK2: the pages are the maker's, and an
            // end with none left still takes PIPE_BUF)
            Some(Status::NoMemory) => return if done > 0 { Ok(done) } else { Err(12) },
            // (a buffer that is not the caller's memory)
            Some(Status::InvalidArgs) => return if done > 0 { Ok(done) } else { Err(14) },
            // (a carried handle on a pair that was not made to carry rights)
            Some(Status::NotSupported) if *rights != 0 => return Err(22),
            _ => return if done > 0 { Ok(done) } else { Err(5) },
        }
    }
    Ok(done)
}

/// `siginfo_t` (Linux layout: 128 bytes, the three ints first, then the sender and the value). The channel carries the signal
/// number only, so the sender is not known: `si_pid` and `si_uid` are 0 and `si_code` is `SI_USER` (0).
#[repr(C)]
pub struct SigInfo {
    si_signo: c_int,
    si_errno: c_int,
    si_code: c_int,
    _pad: c_int,
    si_pid: c_int,
    si_uid: u32,
    si_value: usize,
    _rest: [u8; 96],
}

impl SigInfo {
    fn new(sig: c_int) -> Self {
        SigInfo {
            si_signo: sig,
            si_errno: 0,
            si_code: 0,
            _pad: 0,
            si_pid: 0,
            si_uid: 0,
            si_value: 0,
            _rest: [0; 96],
        }
    }

    /// What the taken instance says.
    fn of(sig: c_int, got: &Instance) -> Self {
        let mut s = SigInfo::new(sig);
        s.si_code = got.code;
        s.si_pid = got.pid as c_int;
        s.si_value = got.value as usize;
        s
    }
}

/// `abort`: raise SIGABRT with it unblocked, so a handler runs; if that returns (or the signal was ignored) the disposition goes
/// back to the default and the program ends as killed by SIGABRT (POSIX `abort`).
pub fn abort_signal() -> ! {
    me().mask.fetch_and(!bit(6), Ordering::Relaxed);
    post_thread(6, SI_TKILL);
    deliver();
    TABLE.lock().handler[6] = SIG_DFL;
    terminate(6)
}

/// A write to a stream or socket nobody reads: SIGPIPE is generated for the writing program (POSIX `write`, `send` without
/// `MSG_NOSIGNAL`). Its default action ends the program; when it is caught, blocked or ignored the write fails with `EPIPE`.
pub fn sigpipe() {
    post_thread(13, SI_USER);
    // (the write is over: the handler runs as the outermost entry is left, however many the write made)
    if me().depth.load(Ordering::Relaxed) == 0 {
        deliver_as_left();
    }
}

// ---- the C interface ----

#[repr(C)]
pub struct SigAction {
    handler: Handler,
    mask: u64,
    flags: c_int,
}

fn valid(sig: c_int) -> bool {
    (1..=64).contains(&sig)
}

/// [`cfmt::sigtab::SigTable::discard_ignored`] for the process's set and the calling thread's.
fn discard_ignored(t: &mut Held<'_>, sig: c_int) {
    let me = me();
    let mine = me.pending.load(Ordering::SeqCst);
    let mut own = mine;
    let had = t.pending & bit(sig) != 0 || mine & bit(sig) != 0;
    t.discard_ignored(sig, &mut own, me.mask.load(Ordering::Relaxed));
    me.pending.fetch_and(!(mine & !own), Ordering::SeqCst);
    // (what was queued goes with the bits it lost)
    let left = t.pending & bit(sig) != 0 || own & bit(sig) != 0;
    // (a `vfork` child's dispositions are its own: what is queued is its parent's)
    if had && !left && !crate::spawn::in_vfork_child() && t.state.rt.discard(sig) {
        crate::reactor::acknowledge(bit(sig));
    }
}

/// After a disposition is set and the server told of it: if it ignores `sig`, what the server wrote before it heard is taken
/// in, and what is pending goes ([`drop_if_ignored`]).
fn drop_ignored(sig: c_int) {
    if !ignores(&TABLE.lock(), sig) || crate::spawn::in_vfork_child() {
        return;
    }
    crate::reactor::settle();
    drop_if_ignored(&mut TABLE.lock(), sig);
}

fn ignores(t: &Held<'_>, sig: c_int) -> bool {
    match t.handler[sig as usize] {
        SIG_IGN => true,
        SIG_DFL => matches!(
            cfmt::sigtab::default_action(sig),
            cfmt::sigtab::Action::Ignore
        ),
        _ => false,
    }
}

/// `sig`'s new disposition ignores it: what is pending of it is discarded, blocked or not (POSIX). The caller holds the table's lock.
fn drop_if_ignored(t: &mut Held<'_>, sig: c_int) {
    if !ignores(t, sig) || crate::spawn::in_vfork_child() {
        return;
    }
    let me = me();
    t.pending &= !bit(sig);
    PENDING.store(t.pending, Ordering::SeqCst);
    me.pending.fetch_and(!bit(sig), Ordering::SeqCst);
    crate::sigsend::clear_pending(t, bit(sig));
    if t.state.rt.discard(sig) {
        crate::reactor::acknowledge(bit(sig));
    }
    // (a timer whose signal went reports its next expiry)
    crate::ptimer::taken_in(t.timers(), sig, None);
    crate::ptimer::taken_in(t.timers(), sig, Some(crate::thread::my_tid()));
    for i in 0..t.timers().count() {
        if let Some(tid) = t.timers().waiting_on_thread(i, sig) {
            crate::ptimer::taken_in(t.timers(), sig, Some(tid));
        }
    }
}

/// [`discard_ignored`], and the timers whose signal it dropped are armed to report again. The caller holds the table's lock.
fn discard_and_rearm(t: &mut Held<'_>, sig: c_int) {
    let had = (
        t.pending & bit(sig) != 0,
        me().pending.load(Ordering::SeqCst) & bit(sig) != 0,
    );
    discard_ignored(t, sig);
    if had.0 && t.pending & bit(sig) == 0 {
        crate::ptimer::taken_in(t.timers(), sig, None);
    }
    if had.1 && me().pending.load(Ordering::SeqCst) & bit(sig) == 0 {
        crate::ptimer::taken_in(t.timers(), sig, Some(crate::thread::my_tid()));
    }
    // (a timer's signal can be pending, ignored, on a thread other than this one: it was discarded when it came)
    let ignored = match t.handler[sig as usize] {
        SIG_IGN => true,
        SIG_DFL => matches!(
            cfmt::sigtab::default_action(sig),
            cfmt::sigtab::Action::Ignore | cfmt::sigtab::Action::Continue
        ),
        _ => false,
    };
    // (a `vfork` child's dispositions are its own, and the threads and timers it would look at are its parent's)
    if !ignored || crate::spawn::in_vfork_child() {
        return;
    }
    // (and for the process, with the caller blocking it: if another thread did not, it was discarded too)
    if t.pending & bit(sig) != 0 && crate::sigsend::open_thread(t, sig).is_some() {
        t.pending &= !bit(sig);
        crate::ptimer::taken_in(t.timers(), sig, None);
    }
    if !crate::ptimer::any_waiting(sig) {
        return;
    }
    for i in 0..t.timers().count() {
        let Some(tid) = t.timers().waiting_on_thread(i, sig) else {
            continue;
        };
        let Some(target) = crate::sigsend::by_tid(t, tid) else {
            continue;
        };
        if target.mask.load(Ordering::SeqCst) & bit(sig) == 0 {
            target.pending.fetch_and(!bit(sig), Ordering::SeqCst);
            crate::ptimer::taken_in(t.timers(), sig, Some(tid));
        }
    }
}

/// A handler is new: a signal still pending for the process (a stop's by default wakes no thread for good) goes to a thread that can take it.
fn offer_to_handler(t: &mut Held<'_>, sig: c_int) {
    if t.handler[sig as usize] > SIG_IGN {
        crate::sigsend::route(t, sig);
    }
}

/// The children that have ended are recorded under the disposition of `SIGCHLD` they ended under, before it changes.
fn before_disposition(sig: c_int) {
    // (a timer's signal that is due is made pending before the change, so that one that ignores drops it)
    crate::ptimer::catch_up();
    if sig == SIGCHLD {
        crate::reactor::check();
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigaction(
    sig: c_int,
    act: *const SigAction,
    old: *mut SigAction,
) -> c_int {
    let _entry = crate::sig::enter();
    if !valid(sig) || (!act.is_null() && (sig == SIGKILL || sig == SIGSTOP)) {
        errno::set(22);
        return -1;
    }
    // (the program's memory is read and written with no lock held: a fault under the table's lock could not be delivered)
    let new = if act.is_null() {
        None
    } else {
        // (`SIGKILL` and `SIGSTOP` cannot be blocked: a handler's mask is kept without them, as Linux keeps it)
        let mask = (*act).mask & !(bit(SIGKILL) | bit(SIGSTOP));
        Some(((*act).handler, mask, (*act).flags))
    };
    if let Some((h, ..)) = new {
        if let Err(e) = needs_thread(sig, h) {
            errno::set(e);
            return -1;
        }
    }
    if new.is_some() {
        before_disposition(sig);
    }
    let mut t = TABLE.lock();
    let was = SigAction {
        handler: t.handler[sig as usize],
        mask: t.mask[sig as usize],
        flags: t.flags[sig as usize],
    };
    if let Some((handler, mask, flags)) = new {
        child_sets(sig);
        discard_and_rearm(&mut t, sig);
        t.handler[sig as usize] = handler;
        t.mask[sig as usize] = mask;
        t.flags[sig as usize] = flags;
        offer_to_handler(&mut t, sig);
    }
    let now = (
        t.handler[sig as usize],
        t.mask[sig as usize],
        t.flags[sig as usize],
    );
    drop(t);
    if !act.is_null() && !told_of(sig, now, (was.handler, was.mask, was.flags)) {
        errno::set(12);
        return -1;
    }
    if !act.is_null() {
        drop_ignored(sig);
    }
    if !old.is_null() {
        *old = was;
    }
    0
}

/// Tell the server of the disposition of `sig` just set to `now` (handler, mask, flags). It acts on what it was told, so a change it cannot
/// be told of is undone (to `was`, unless another thread has changed it since), and told again later: else a signal could end a process for
/// the handler it has. False then.
fn told_of(sig: c_int, now: (usize, u64, i32), was: (usize, u64, i32)) -> bool {
    if crate::pids::publish() {
        return true;
    }
    let mut t = TABLE.lock();
    let i = sig as usize;
    if (t.handler[i], t.mask[i], t.flags[i]) == now {
        (t.handler[i], t.mask[i], t.flags[i]) = was;
    }
    drop(t);
    OWED.store(true, Ordering::Release);
    false
}

#[no_mangle]
pub extern "C" fn signal(sig: c_int, h: Handler) -> Handler {
    let _entry = crate::sig::enter();
    if !valid(sig) || sig == SIGKILL || sig == SIGSTOP {
        errno::set(22);
        return SIG_ERR;
    }
    if let Err(e) = needs_thread(sig, h) {
        errno::set(e);
        return SIG_ERR;
    }
    before_disposition(sig);
    let mut t = TABLE.lock();
    let old = t.handler[sig as usize];
    let was = (old, t.mask[sig as usize], t.flags[sig as usize]);
    child_sets(sig);
    discard_and_rearm(&mut t, sig);
    t.handler[sig as usize] = h;
    t.mask[sig as usize] = 0;
    t.flags[sig as usize] = SA_RESTART;
    offer_to_handler(&mut t, sig);
    drop(t);
    if !told_of(sig, (h, 0, SA_RESTART), was) {
        errno::set(12);
        return SIG_ERR;
    }
    drop_ignored(sig);
    old
}

#[no_mangle]
pub extern "C" fn raise(sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if sig == 0 {
        return 0;
    }
    if !valid(sig) {
        errno::set(22);
        return -1;
    }
    post_thread(sig, SI_TKILL);
    // (tell the threads that wait for a signal, `sigwait` and the like: they sleep on the reactor's change bell. Not in `post_from`: the reactor posts
    // from under its own lock, which this takes)
    crate::reactor::changed();
    deliver_as_left();
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigprocmask(how: c_int, set: *const u64, old: *mut u64) -> c_int {
    let _entry = crate::sig::enter();
    let me = me();
    let mut mask = me.mask.load(Ordering::Relaxed);
    if !old.is_null() {
        *old = mask;
    }
    if !set.is_null() {
        let s = *set & !(bit(SIGKILL) | bit(SIGSTOP));
        match how {
            SIG_BLOCK => mask |= s,
            SIG_UNBLOCK => mask &= !s,
            SIG_SETMASK => mask = s,
            _ => {
                errno::set(22);
                return -1;
            }
        }
        let was = me.mask.swap(mask, Ordering::SeqCst);
        crate::sigsend::masks_changed(was);
        mask_changed();
        // (what is newly blocked and the server could not be told of would still take its default action there)
        if mask & !was != 0 && OWED.load(Ordering::Acquire) && !crate::pids::publish() {
            me.mask.store(was, Ordering::SeqCst);
            crate::sigsend::masks_changed(mask);
            mask_changed();
            errno::set(12);
            return -1;
        }
        // (what this unblocks may be at the server's connection)
        if was & !mask != 0 {
            crate::reactor::check();
        }
    }
    deliver_as_left();
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigpending(set: *mut u64) -> c_int {
    let _entry = crate::sig::enter();
    crate::reactor::check();
    crate::reactor::catch_up();
    *set = pending() & me().mask.load(Ordering::Relaxed);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigsuspend(mask: *const u64) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let held = match mask_for_wait(*mask) {
        Ok(h) => h,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    let why = wait_for_a_handler();
    mask_after_wait(held);
    errno::set(why);
    -1
}

#[no_mangle]
pub extern "C" fn pause() -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    errno::set(wait_for_a_handler());
    -1
}

/// `pause` and `sigsuspend`: until a handler has run (`EINTR`), or what the server holds for this process cannot be asked for (`ENOMEM`).
fn wait_for_a_handler() -> c_int {
    loop {
        // (read before the look: what it, or another thread's, brings after this ends the wait below)
        let change = crate::reactor::changes();
        crate::reactor::check();
        crate::reactor::catch_up();
        // (what is due runs, whatever else could not be asked for: read first, so that a refusal that comes with a signal after the
        // delivery is found by the next pass, which the refusal wakes)
        let refused = crate::reactor::refused();
        if deliver().ran {
            return EINTR;
        }
        if refused {
            return 12;
        }
        if matches!(wait_change(change, u64::MAX, false), Wait::Interrupted) {
            return EINTR;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigemptyset(set: *mut u64) -> c_int {
    *set = 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigfillset(set: *mut u64) -> c_int {
    *set = u64::MAX;
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigaddset(set: *mut u64, sig: c_int) -> c_int {
    if !valid(sig) {
        errno::set(22);
        return -1;
    }
    *set |= bit(sig);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigdelset(set: *mut u64, sig: c_int) -> c_int {
    if !valid(sig) {
        errno::set(22);
        return -1;
    }
    *set &= !bit(sig);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigismember(set: *const u64, sig: c_int) -> c_int {
    if !valid(sig) {
        errno::set(22);
        return -1;
    }
    c_int::from(*set & bit(sig) != 0)
}

#[no_mangle]
pub unsafe extern "C" fn sigisemptyset(set: *const u64) -> c_int {
    c_int::from(*set == 0)
}

#[no_mangle]
pub extern "C" fn getpid() -> c_int {
    match own_pid() {
        0 => 1,
        p => p as c_int,
    }
}

/// The pid of the process that made this one (1 where there is no process server). In a `vfork` child it is the pid of
/// the process the child is running in, as it is for a real one.
#[no_mangle]
pub extern "C" fn getppid() -> c_int {
    if crate::spawn::in_vfork_child() {
        return getpid();
    }
    let _entry = crate::sig::enter();
    // (a parent that has ended is told of on the connection, which the signal thread may not be there to read)
    crate::reactor::check();
    match crate::pids::ppid() {
        0 => 1,
        p => p as c_int,
    }
}

/// The process's group.
#[no_mangle]
pub extern "C" fn getpgrp() -> c_int {
    let _entry = crate::sig::enter();
    crate::reactor::check();
    // (a group made outside the program's scope has no number here: 0, which `kill(-getpgrp())` takes for the caller's own group)
    match crate::pids::pgrp() {
        0 if crate::pids::conn() == 0 => 1,
        p => p as c_int,
    }
}

/// The errno of a refusal of the process server's.
fn group_errno(e: i32) -> c_int {
    use proto::pid::status;
    match e {
        status::NO_PROCESS => 3, // ESRCH
        status::PERMISSION => 1, // EPERM
        status::ACCESS => 13,    // EACCES
        status::NO_MEMORY => 12, // ENOMEM
        _ => 22,                 // EINVAL
    }
}

fn group_fail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

/// `setpgid`: the process server's rules (POSIX's). A `vfork` child has no group of its own to set.
#[no_mangle]
pub extern "C" fn setpgid(pid: c_int, pgid: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if pgid < 0 || pid < 0 {
        return group_fail(22);
    }
    let pidd = crate::pids::conn();
    if pidd == 0 || crate::spawn::in_vfork_child() {
        return 0;
    }
    match rt::pid::setpgid(pidd, pid as u32, pgid as u32) {
        Ok(()) => {
            let me = getpid();
            let of = if pid == 0 { me } else { pid };
            let group = if pgid == 0 { of } else { pgid };
            if of == me {
                crate::pids::set_pgrp(group as u32);
            } else {
                // (a wait for the group finds the child in it from now, not from the server's next word)
                crate::spawn::child_moved(of as u32, group as u32);
            }
            0
        }
        Err(e) => group_fail(group_errno(e)),
    }
}

/// `setsid`: a new session and group of the caller's own.
#[no_mangle]
pub extern "C" fn setsid() -> c_int {
    let _entry = crate::sig::enter();
    let pidd = crate::pids::conn();
    if pidd == 0 || crate::spawn::in_vfork_child() {
        return group_fail(1);
    }
    match rt::pid::setsid(pidd) {
        Ok(sid) => {
            crate::pids::set_pgrp(sid);
            sid as c_int
        }
        Err(e) => group_fail(group_errno(e)),
    }
}

/// The group and session of `pid` (0: the caller), as the server has them.
fn group_and_session(pid: c_int) -> Result<(u32, u32), c_int> {
    if pid < 0 {
        return Err(3);
    }
    let pidd = crate::pids::conn();
    if pidd == 0 {
        return if pid == 0 || pid == getpid() {
            Ok((1, 1))
        } else {
            Err(3)
        };
    }
    let of = if pid == getpid() { 0 } else { pid as u32 };
    rt::pid::getpg(pidd, of).map_err(group_errno)
}

#[no_mangle]
pub extern "C" fn getpgid(pid: c_int) -> c_int {
    let _entry = crate::sig::enter();
    group_and_session(pid).map_or_else(group_fail, |g| g.0 as c_int)
}

#[no_mangle]
pub extern "C" fn getsid(pid: c_int) -> c_int {
    let _entry = crate::sig::enter();
    group_and_session(pid).map_or_else(group_fail, |g| g.1 as c_int)
}

/// `killpg`: the group `pgrp` (0: the caller's).
#[no_mangle]
pub extern "C" fn killpg(pgrp: c_int, sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if pgrp < 0 {
        return group_fail(22);
    }
    crate::spawn::kill_pid(pgrp.saturating_neg(), sig)
}

/// Take the lowest-numbered pending signal in `set` (they should be blocked), waiting until `deadline` (absolute ms; `u64::MAX`
/// for ever, 0 for a look only): the signal, and a timer's value if it was one's. The errno: `EINTR` (a handler ran first), `EAGAIN`
/// (the time passed first), `ENOMEM` (what the server holds cannot be asked for).
fn wait_for(set: u64, deadline: u64) -> Result<(c_int, Instance), c_int> {
    let wanted = set & !(bit(SIGKILL) | bit(SIGSTOP));
    loop {
        // (read before the pending set is looked at: a signal posted after this ends the wait below)
        let change = crate::reactor::changes();
        crate::reactor::check();
        crate::reactor::catch_up();
        let got = {
            let mut t = TABLE.lock();
            let ready = (t.pending | me().pending.load(Ordering::SeqCst)) & wanted;
            (ready != 0).then(|| {
                let n = ready.trailing_zeros() as c_int + 1;
                let from = take_one(&mut t, n);
                (n, instance(&mut t, n, from, me()))
            })
        };
        if let Some(got) = got {
            return Ok(got);
        }
        if crate::reactor::refused() {
            return Err(12);
        }
        let now = rt::sys::clock_get();
        if now >= deadline {
            return Err(11);
        }
        // (a signal another thread raises rings the change bell (`raise`): the wait has no tick, only the caller's own deadline, NR13)
        match wait_change_local(change, deadline) {
            Wait::Interrupted => {
                // (the handler was another signal's; `wanted` is looked at once more before the answer)
                if pending() & wanted == 0 || crate::cancel::interrupts() {
                    return Err(EINTR);
                }
            }
            // (what the sleep needs is refused)
            Wait::NoRoom => return Err(12),
            _ => {}
        }
    }
}

/// `sigwait`: wait for a signal in `set`.
#[no_mangle]
pub unsafe extern "C" fn sigwait(set: *const u64, sig: *mut c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // (the signal thread hears the server while this waits: with none, the thread reads the connection itself)
    let _ = crate::sigthread::need(false);
    // (`sigwait` has no EINTR: a handler of another signal runs and the wait goes on)
    loop {
        match wait_for(*set, u64::MAX) {
            Ok((n, _)) => {
                *sig = n;
                return 0;
            }
            Err(12) => return 12,
            Err(_) => {}
        }
        if crate::cancel::interrupts() {
            return EINTR; // (the thread ends as this returns)
        }
    }
}

/// `sigwaitinfo` and `sigtimedwait`: as `sigwait`, returning the signal number (and its `siginfo_t` if `info` is not null). The
/// timeout is a `timespec` (`seconds`, `nanoseconds`), null for no limit; when it passes the call fails with `EAGAIN`.
#[no_mangle]
pub unsafe extern "C" fn sigtimedwait(
    set: *const u64,
    info: *mut SigInfo,
    timeout: *const [i64; 2],
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let deadline = if timeout.is_null() {
        u64::MAX
    } else {
        let [s, ns] = *timeout;
        if s < 0 || !(0..1_000_000_000).contains(&ns) {
            errno::set(22);
            return -1;
        }
        rt::sys::clock_get() + (s as u64) * 1000 + (ns as u64).div_ceil(1_000_000) + 1
    };
    match wait_for(*set, deadline) {
        Ok((n, got)) => {
            if !info.is_null() {
                *info = SigInfo::of(n, &got);
            }
            n
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigwaitinfo(set: *const u64, info: *mut SigInfo) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    sigtimedwait(set, info, core::ptr::null())
}

/// `pthread_kill`: a signal for one thread of this process. A thread that has ended and is not yet joined takes none (and the call succeeds).
#[no_mangle]
pub unsafe extern "C" fn pthread_kill(th: usize, sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    let t = th as *const rt::tls::Tcb;
    if t.is_null() {
        return 3; // ESRCH
    }
    if sig != 0 && !valid(sig) {
        return 22;
    }
    // SAFETY: a `pthread_t` of a thread that has not been joined.
    let target = unsafe { &*core::ptr::addr_of!((*t).signal) };
    if sig == 0 {
        return 0;
    }
    if core::ptr::eq(target, me()) {
        send_self(sig);
    } else {
        send_other_thread(TABLE.lock(), target, sig, own_sender(SI_TKILL));
    }
    0
}

/// `pthread_sigqueue`: [`pthread_kill`] with a value, `si_code` `SI_QUEUE`. A real-time signal queues; EAGAIN with no memory for it.
#[no_mangle]
pub unsafe extern "C" fn pthread_sigqueue(th: usize, sig: c_int, value: usize) -> c_int {
    let _entry = crate::sig::enter();
    let t = th as *const rt::tls::Tcb;
    if t.is_null() {
        return 3; // ESRCH
    }
    if sig != 0 && !valid(sig) {
        return 22;
    }
    if sig == 0 {
        return 0;
    }
    // SAFETY: a `pthread_t` of a thread that has not been joined.
    let target = unsafe { &*core::ptr::addr_of!((*t).signal) };
    let from = Sender {
        value: value as u64,
        ..own_sender(SI_QUEUE)
    };
    let mine = core::ptr::eq(target, me());
    let mut h = TABLE.lock();
    if target.gone.load(Ordering::SeqCst) != 0 {
        return 0;
    }
    if target.pending.load(Ordering::SeqCst) & bit(sig) == 0 {
        say_sender(sig, from);
    }
    if !queue_thread(&mut h, target, sig, from) {
        return 11; // EAGAIN
    }
    if mine {
        send_to_thread(target, sig);
        drop(h);
        crate::reactor::changed();
        deliver_as_left();
    } else {
        send_other(h, target, sig, false);
    }
    0
}

/// `sigqueue`: a signal with a value, `si_code` `SI_QUEUE`, for a process. A real-time signal queues, in order, as memory of the
/// sender's: EAGAIN when it cannot pay for one more.
#[no_mangle]
pub extern "C" fn sigqueue(pid: c_int, sig: c_int, value: usize) -> c_int {
    let _entry = crate::sig::enter();
    let fail = |e: c_int| {
        errno::set(e);
        -1
    };
    if sig != 0 && !valid(sig) {
        return fail(22);
    }
    if pid <= 0 {
        return fail(3); // ESRCH
    }
    let from = Sender {
        value: value as u64,
        ..own_sender(SI_QUEUE)
    };
    if pid == getpid() {
        return if sig == 0 || queue_self(sig, from) {
            0
        } else {
            fail(11)
        };
    }
    let conn = crate::pids::conn();
    if conn == 0 {
        // (with no process server a value goes to nobody but oneself)
        return crate::spawn::kill_pid(pid, sig);
    }
    match rt::pid::queue(
        conn,
        pid as u32,
        sig as u32,
        i32::from(SI_QUEUE),
        from.value,
    ) {
        Ok(_) => 0,
        Err(e) => fail(crate::spawn::queue_errno(e)),
    }
}

/// `tgkill`: [`pthread_kill`] by kernel thread id, in this process only.
#[no_mangle]
pub extern "C" fn tgkill(tgid: c_int, tid: c_int, sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if (sig != 0 && !valid(sig)) || tgid <= 0 || tid <= 0 {
        errno::set(22);
        return -1;
    }
    if tgid == getpid() {
        // (the caller itself first: a thread with no handle is on no list)
        if tid as u64 == crate::thread::my_tid() {
            if sig != 0 {
                send_self(sig);
            }
            return 0;
        }
        let mut h = TABLE.lock();
        // (the thread is found and sent to under one take of the lock, which keeps it alive)
        if let Some(t) = crate::sigsend::by_tid(&mut h, tid as u64) {
            if sig != 0 {
                send_other_thread(h, t, sig, own_sender(SI_TKILL));
            }
            return 0;
        }
    }
    errno::set(3); // ESRCH
    -1
}

/// A signal for the calling thread from `pthread_kill`: delivered before the call returns, unless blocked.
fn send_self(sig: c_int) {
    post_thread(sig, SI_TKILL);
    crate::reactor::changed();
    deliver_as_left();
}

/// A timer's signal for the thread `tid` (`sigsend::send_thread`), under the lock the signal thread holds.
pub(crate) fn send_timer_held(mut h: Held<'static>, sig: c_int, tid: u64) {
    if let Some(t) = crate::sigsend::by_tid(&mut h, tid) {
        send_other(h, t, sig, true);
    }
}

/// The wall clock has stepped (the signal thread): the timers armed for a wall-clock time are turned again, and each thread asleep until one is
/// interrupted, to turn its own. (The one walk of the threads, made once a step.)
pub(crate) fn stepped() {
    crate::ptimer::stepped();
    let mut h = TABLE.lock();
    crate::sigsend::interrupt_sleepers(&mut h);
}

/// `pthread_kill`'s and `tgkill`'s signal for another thread.
fn send_other_thread(mut h: Held<'_>, target: &SignalState, sig: c_int, from: Sender) {
    if target.gone.load(Ordering::SeqCst) == 0 {
        if target.pending.load(Ordering::SeqCst) & bit(sig) == 0 {
            say_sender(sig, from);
        }
        // (with no room for a record, it is pending with no more than the sender's word of it)
        let _ = queue_thread(&mut h, target, sig, from);
    }
    send_other(h, target, sig, false);
}

/// A signal for another thread: under the lock `h`, which is what keeps `target` alive.
fn send_other(mut h: Held<'_>, target: &SignalState, sig: c_int, timer: bool) {
    let stop = crate::sigsend::send_thread(&mut h, target, sig, timer);
    // (a timer's signal that stops is taken by the stopping: its report is armed again)
    if stop && timer {
        let tid = crate::sigsend::tid_of(&mut h, target);
        crate::ptimer::taken_in(h.timers(), sig, Some(tid));
    }
    drop(h);
    if stop {
        crate::spawn::stop_self(sig);
    }
    // (tell the threads that wait for a signal: `sigwait` and the like sleep on the change bell)
    crate::reactor::changed();
}
