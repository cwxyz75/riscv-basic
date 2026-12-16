//! Work that may wait on a client's pager, done off a server's loop (T377).
//!
//! A VMO is legal tender: no server refuses one for what backs it. A page of a client's pager VMO is supplied by the client, so a read of it can take as long as the
//! client likes. A server therefore never reads such a VMO in the thread that serves its other clients: it starts a [`Task`], a thread of its own for that one request,
//! and goes on. The task's end is an **event** the server binds on its port (or waits on with the other things it serves): when it is up the server takes the result
//! with [`Task::take`]. What the stalled request holds is what the task holds (a thread and its stack, the buffer it reads into), bounded by what the server admits
//! per client (the connection's account, or one request at a time per client): a stalled pager costs the client that asked, and nobody else.
//!
//! **Cancelling.** [`Task::cancel`] (or dropping the task) interrupts the thread (`thread_interrupt`: a wait for a pager's page ends with INTERRUPTED, as it does
//! for the pager's death or a kill) and sets the task's [`Token`]; the thread drops its result and goes. It is the server's to call when the client's connection or
//! process goes. Nothing waits for the thread: its state is shared (`Arc`), so the server may drop its side at once.
//!
//! No lock is held across a wait: the only lock is the one-word result slot, taken for a store or a take (CONCURRENCY.md, rules 2, 3 and 8: the wait is for a
//! named piece of work that finishes, or ends with the pager's death or an interrupt; no timeout).

extern crate alloc;

use crate::sync::Mutex;
use crate::{sys, SpawnArgs};
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

/// The signal of the task's event while its result is ready (a user signal bit, `abi::signals::USER_MASK`).
pub const DONE: u32 = 1 << 24;

/// Told to the task's body: has the server cancelled it? A body that does more than one step looks between them.
pub struct Token {
    cancelled: AtomicBool,
}

impl Token {
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// `sys::vmo_read_all` that looks at the token **immediately before** each call that may wait for a pager. [`Task::cancel`] sets the flag and then interrupts, and
    /// an interrupt is taken by the thread's next sleep of any kind (a contended heap lock, say): a read that began after the flag was set sees it here, so a
    /// cancel is never lost to an earlier sleep. INTERRUPTED if cancelled.
    pub fn read_all(&self, vmo: u64, offset: u64, buf: &mut [u8]) -> i32 {
        let mut at = 0usize;
        while at < buf.len() {
            let n = (buf.len() - at).min(abi::limits::MAX_MSG_BYTES);
            loop {
                if self.cancelled() {
                    return abi::status::Status::Interrupted.code();
                }
                let r = sys::vmo_read(vmo, offset + at as u64, buf[at..].as_mut_ptr(), n);
                if r.status == abi::status::Status::Retry.code() {
                    continue;
                }
                if r.status != 0 {
                    return r.status;
                }
                break;
            }
            at += n;
        }
        0
    }
}

struct Shared<T> {
    /// The result, put there by the thread and taken by the server.
    result: Mutex<Option<T>>,
    token: Token,
    /// The event the thread raises [`DONE`] on; closed when the last of the two sides lets go.
    event: u64,
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        sys::handle_close(self.event);
    }
}

/// One request's work in a thread of its own.
pub struct Task<T> {
    shared: Arc<Shared<T>>,
    /// The thread's handle (INTERRUPT is MANAGE); 0 once it has been let go.
    thread: u64,
}

struct Start<F, T> {
    f: F,
    shared: Arc<Shared<T>>,
}

extern "C" fn entry<F, T>(arg: u64)
where
    F: FnOnce(&Token) -> T + Send + 'static,
    T: Send + 'static,
{
    // SAFETY: `arg` is the pointer `Task::start` made from a `Box<Start<F, T>>` of these very types and handed to exactly one thread, this one.
    let b: Box<Start<F, T>> = unsafe { Box::from_raw(arg as *mut Start<F, T>) };
    let Start { f, shared } = *b;
    let out = f(&shared.token);
    if shared.token.cancelled() {
        // (`thread_exit` does not return: what the body made is dropped here, a process handle with it)
        drop(out);
    } else {
        *shared.result.lock() = Some(out);
        sys::event_signal(shared.event, 0, DONE);
    }
    drop(shared);
    sys::thread_exit(0)
}

impl<T: Send + 'static> Task<T> {
    /// Start `f` in a new thread of this process. `None` when the machine has no room for the thread, its event or the record (the caller refuses the request
    /// as it refuses any that cannot be held: the status the kernel gave is `NO_MEMORY` or `QUOTA`, and no server asked for a wait).
    pub fn start<F>(f: F) -> Result<Task<T>, i32>
    where
        F: FnOnce(&Token) -> T + Send + 'static,
    {
        let ev = sys::event_create();
        if ev.status != 0 {
            return Err(ev.status);
        }
        let shared = Arc::new(Shared {
            result: Mutex::new(None),
            token: Token {
                cancelled: AtomicBool::new(false),
            },
            event: ev.a1 as u64,
        });
        let boxed = Box::new(Start {
            f,
            shared: shared.clone(),
        });
        let raw = Box::into_raw(boxed);
        let rec = SpawnArgs {
            entry: entry::<F, T> as extern "C" fn(u64) as usize as u64,
            arg: raw as u64,
            ..SpawnArgs::default()
        };
        let me = sys::process_self().a1 as u64;
        let t = sys::thread_spawn(me, &rec);
        if t.status != 0 {
            // SAFETY: the thread did not start, so nothing else holds `raw`.
            drop(unsafe { Box::from_raw(raw) });
            return Err(t.status);
        }
        Ok(Task {
            shared,
            thread: t.a1 as u64,
        })
    }

    /// The event to bind (`signals`: [`DONE`]) or wait on.
    pub fn event(&self) -> u64 {
        self.shared.event
    }

    /// The result, once the thread has finished (once only).
    pub fn take(&mut self) -> Option<T> {
        let r = self.shared.result.lock().take();
        if r.is_some() {
            self.release();
        }
        r
    }

    /// Has the thread finished?
    pub fn is_done(&self) -> bool {
        self.shared.result.lock().is_some()
    }

    fn release(&mut self) {
        if self.thread != 0 {
            sys::handle_close(self.thread);
            self.thread = 0;
        }
    }

    /// End the request: the thread is interrupted and its result, whenever it comes, is dropped.
    pub fn cancel(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.shared.token.cancelled.store(true, Ordering::Release);
        if self.thread != 0 {
            sys::thread_interrupt(self.thread);
        }
        self.release();
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if self.thread != 0 {
            self.shared.token.cancelled.store(true, Ordering::Release);
            sys::thread_interrupt(self.thread);
            sys::handle_close(self.thread);
            self.thread = 0;
        }
    }
}
