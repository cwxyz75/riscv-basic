//! Reading a VMO without waiting for it: read requests, and a long read as a sequence of them (AVR3, OD416, S4-SPEC amendment of 2026-12-16 item 4).
//!
//! A VMO is legal tender: no server refuses one for what backs it, and a page of a client's pager VMO is supplied by the client, so a read of it can take as long as
//! the client likes. A server never reads such a VMO in the thread that serves its other clients, and keeps no thread for it either: it makes a **read request**
//! (`vmo_read_async`, a kernel object that raises READABLE when the read is complete), binds it on the port its service loop waits on, and goes on. This module is the
//! userspace half every server shares:
//!
//! * [`Request`] owns the request's handle. `start`, [`Request::handle`] (to bind), [`Request::result`] (`Pending`, or the bytes, or the outcome). **Dropping it closes
//!   the handle, which is the cancel**: the kernel frees the request (what the client was charged is credited back) whether it was waiting for a page or complete.
//!   There is no `Clone` and no way to take the handle out, so none is leaked.
//! * [`Reader`] drives `svc::aread::Plan` over `Request`s: a read of any length is a sequence of requests of at most `MAX_MSG_BYTES`, **one outstanding at a time**,
//!   into a [`Sink`] (a `Vec` reserved fallibly up front, or a `vmo_write` into a VMO the caller made, at an offset). [`Reader::advance`] is called when the bound
//!   key fires: it takes the result, feeds the sink, starts the next request, and says whether the handle to bind changed. Dropping a `Reader` cancels the read.
//! * Binding is [`crate::service::Core::bind_read`]: the request is bound under a server key (top bit set, like every key that is not a connection's) with `ONESHOT`
//!   for READABLE; the completion arrives in `Service::other_event(key, observed)` as a signal and carries no payload. A server keeps its readers in a map by key
//!   (a `BTreeMap`, or the slot table it has for parked connections): found by the key the port reports, removed by key; nothing walks a list of requests.
//!
//! Nothing here waits, retries or polls: a refusal (`QUOTA`, `NO_MEMORY`) is a plain failure of the call that was refused, and a read that cannot finish ends with its
//! outcome (the pager's status) as an event.

use crate::sys;
use abi::limits::MAX_MSG_BYTES;
use abi::status::Status;
use core::task::Poll;
use falloc::FVec;
use svc::aread::{Plan, Step};

/// One read request: the kernel object, and the only handle to it.
#[derive(Debug)]
pub struct Request {
    handle: u64,
}

impl Request {
    /// Ask the kernel to read `len` bytes (1 to `MAX_MSG_BYTES`) of `vmo` from `offset`, charged to `job` (a job handle with MANAGE; 0: the caller's own). The call
    /// returns at once whatever backs the VMO. `Err` is the kernel's status (`QUOTA`, `NO_MEMORY`, `INVALID_ARGS`, ...): nothing was made.
    pub fn start(vmo: u64, offset: u64, len: u64, job: u64) -> Result<Request, i32> {
        let r = sys::vmo_read_async(vmo, offset, len, job);
        if r.status != 0 {
            return Err(r.status);
        }
        Ok(Request {
            handle: r.a1 as u64,
        })
    }

    /// The request's handle, to bind on a port (READABLE, `ONESHOT`) or to wait on. It stays this request's: do not close it.
    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// The result, if the read is complete: `Ready(Ok(n))` has put `n` bytes at the start of `buf` (`buf` must hold the request's length); `Ready(Err(outcome))` is the
    /// read's failure (the pager's status, `BAD_HANDLE` for a VMO that went, ...) or a refusal of the result call (`BUFFER_TOO_SMALL`, `NO_MEMORY`); `Pending` is a
    /// request that is not complete (nothing changed).
    pub fn result(&mut self, buf: &mut [u8]) -> Poll<Result<usize, i32>> {
        let r = sys::vmo_read_result(self.handle, buf.as_mut_ptr(), buf.len());
        if r.status == Status::ShouldWait.code() {
            return Poll::Pending;
        }
        if r.status != 0 {
            return Poll::Ready(Err(r.status));
        }
        // (a1 is the read's outcome as a signed number: 0 for OK, else the status of its failure)
        let outcome = r.a1 as isize as i32;
        if outcome != 0 {
            return Poll::Ready(Err(outcome));
        }
        Poll::Ready(Ok(r.a2))
    }
}

impl Drop for Request {
    /// Closing the handle is the cancel (OD416).
    fn drop(&mut self) {
        sys::handle_close(self.handle);
    }
}

/// Bind the read request [`Reader::handle`] names on `port` under `key` (top bit set or otherwise not a key of the caller's other objects): `ONESHOT` for READABLE, so the completion
/// arrives once. For a server that has no [`crate::service::Core`] (the shell's own port): `Core::bind_read` is this on the core's port. `false` if the reader has no request or the port cannot
/// bind it (`QUOTA`, `NO_MEMORY`: the caller ends the read, dropping the reader, which cancels it).
pub fn bind(port: u64, r: &Reader, key: u64) -> bool {
    r.handle().is_some_and(|h| {
        sys::port_bind_flags(
            port,
            h,
            abi::signals::READABLE,
            key,
            abi::port_flags::ONESHOT,
        )
        .status
            == 0
    })
}

/// Arm the `ONESHOT` binding of `key` on `port` again (see [`Advance::rebind`]).
pub fn rearm(port: u64, key: u64) -> bool {
    sys::port_rearm(port, key).status == 0
}

/// Where a [`Reader`]'s bytes go.
#[derive(Debug)]
pub enum Sink {
    /// A `Vec`, reserved up front for the whole read (fallibly): [`Reader::take`] gives it when the read is done.
    ToVec(FVec<u8>),
    /// A VMO the caller made (and keeps the handle to), written with `vmo_write` from `at` on.
    ToVmo { vmo: u64, at: u64 },
}

impl Sink {
    /// A `Vec` sink with room for `len` bytes, or `NO_MEMORY` (the caller's heap cannot hold a read that big: nothing is held).
    pub fn to_vec(len: u64) -> Result<Sink, i32> {
        let n = usize::try_from(len).map_err(|_| Status::NoMemory.code())?;
        let v = FVec::try_with_capacity(n).map_err(|_| Status::NoMemory.code())?;
        Ok(Sink::ToVec(v))
    }
}

/// What [`Reader::advance`] says.
#[derive(Debug, PartialEq, Eq)]
pub struct Advance {
    /// `Pending`: the read goes on (the request that fired was not complete, or the next one was started). `Ready(Ok(()))`: every byte is in the sink. `Ready(Err(c))`:
    /// the read ended with this status; the sink holds what it had.
    pub poll: Poll<Result<(), i32>>,
    /// Whether the handle to bind is a new one (the binding of a finished request ended with its handle): bind [`Reader::handle`] under the same key. When it is
    /// false with `Pending`, the request is the same one and its `ONESHOT` binding is still there, disarmed by its report: arm it again
    /// ([`crate::service::Core::rearm_read`]).
    pub rebind: bool,
}

/// A read of any length as a sequence of read requests, one outstanding at a time.
pub struct Reader {
    src: u64,
    job: u64,
    plan: Plan,
    req: Option<Request>,
    sink: Sink,
    /// Where in the sink's VMO the next bytes go (`ToVmo`).
    written: u64,
    /// The buffer a request's result is copied into (at most `MAX_MSG_BYTES`, made once).
    buf: FVec<u8>,
    /// The last failure was the sink's write, not the read.
    sink_failed: bool,
}

impl Reader {
    /// Begin reading `len` bytes of `vmo` (the caller's handle, only read) from `offset` into `sink`, each request charged to `job` (0: the caller's own). The first
    /// request is made; [`Reader::handle`] is its handle. `Err` is the kernel's status or `NO_MEMORY` (the result buffer): nothing is left made. A read of 0 bytes has no
    /// request: [`Reader::handle`] is `None` and the first [`Reader::advance`] says `Ready(Ok(()))`.
    pub fn start(vmo: u64, offset: u64, len: u64, job: u64, sink: Sink) -> Result<Reader, i32> {
        let Some(plan) = Plan::new(offset, len) else {
            return Err(Status::InvalidArgs.code());
        };
        let n = len.min(MAX_MSG_BYTES as u64) as usize;
        let mut buf = FVec::try_with_capacity(n).map_err(|_| Status::NoMemory.code())?;
        buf.try_resize(n, 0).map_err(|_| Status::NoMemory.code())?;
        let mut r = Reader {
            src: vmo,
            job,
            plan,
            req: None,
            sink,
            written: 0,
            buf,
            sink_failed: false,
        };
        match r.next_request() {
            Ok(_) => Ok(r),
            Err(c) => Err(c),
        }
    }

    /// The current request's handle, to bind under the caller's key (see [`crate::service::Core::bind_read`]); `None` when no request is outstanding (the read is done,
    /// failed or empty).
    pub fn handle(&self) -> Option<u64> {
        self.req.as_ref().map(Request::handle)
    }

    /// Whether the last failure was the sink's write (a full or refusing VMO) and not the read's own outcome.
    pub fn sink_failed(&self) -> bool {
        self.sink_failed
    }

    /// The bytes read so far of a [`Sink::ToVec`] read, taken (the sink is left empty); empty for a VMO sink.
    pub fn take(&mut self) -> FVec<u8> {
        match &mut self.sink {
            Sink::ToVec(v) => core::mem::take(v),
            Sink::ToVmo { .. } => FVec::new(),
        }
    }

    /// Ask the plan for the next request and make it. `Ok(true)` if one was made, `Ok(false)` if the read is done.
    fn next_request(&mut self) -> Result<bool, i32> {
        match self.plan.poll() {
            Step::Issue { offset, len } => {
                self.req = Some(Request::start(self.src, offset, len, self.job)?);
                Ok(true)
            }
            Step::Done => Ok(false),
            Step::Failed(c) => Err(c),
            Step::Wait => Ok(true),
        }
    }

    /// Called when the key the request is bound under fires (or whenever the caller likes: a request that is not complete is `Pending`). Takes the result, feeds the
    /// sink, starts the next request, and says what to do (see [`Advance`]).
    pub fn advance(&mut self) -> Advance {
        let Some(req) = self.req.as_mut() else {
            // (nothing outstanding: an empty read, or one that has ended)
            return match self.plan.poll() {
                Step::Done => Advance {
                    poll: Poll::Ready(Ok(())),
                    rebind: false,
                },
                Step::Failed(c) => Advance {
                    poll: Poll::Ready(Err(c)),
                    rebind: false,
                },
                _ => Advance {
                    poll: Poll::Pending,
                    rebind: false,
                },
            };
        };
        let got = match req.result(&mut self.buf) {
            Poll::Pending => {
                return Advance {
                    poll: Poll::Pending,
                    rebind: false,
                }
            }
            Poll::Ready(r) => r,
        };
        // (the request is finished with: its handle closes, which ends its binding)
        self.req = None;
        let n = match got {
            Ok(n) => n,
            Err(c) => {
                self.plan.complete(c, 0);
                return self.ended(c);
            }
        };
        if let Err(c) = self.feed(n) {
            self.sink_failed = true;
            self.plan.complete(c, 0);
            return self.ended(c);
        }
        self.plan.complete(0, n);
        match self.next_request() {
            Ok(true) => Advance {
                poll: Poll::Pending,
                rebind: true,
            },
            Ok(false) => Advance {
                poll: Poll::Ready(Ok(())),
                rebind: false,
            },
            Err(c) => self.ended(c),
        }
    }

    fn ended(&mut self, c: i32) -> Advance {
        Advance {
            poll: Poll::Ready(Err(c)),
            rebind: false,
        }
    }

    /// The `n` bytes of the result go to the sink.
    fn feed(&mut self, n: usize) -> Result<(), i32> {
        let Some(bytes) = self.buf.get(..n) else {
            return Err(Status::InvalidArgs.code());
        };
        match &mut self.sink {
            Sink::ToVec(v) => {
                // (reserved for the whole read up front: this never allocates, and a read that would overrun it is refused)
                if v.capacity() - v.len() < n {
                    return Err(Status::NoMemory.code());
                }
                v.try_extend_from_slice(bytes)
                    .map_err(|_| Status::NoMemory.code())?;
                Ok(())
            }
            Sink::ToVmo { vmo, at } => {
                let w = sys::vmo_write(*vmo, *at + self.written, bytes.as_ptr(), n);
                if w.status != 0 {
                    return Err(w.status);
                }
                self.written += n as u64;
                Ok(())
            }
        }
    }
}
