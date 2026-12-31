//! A stream's transfers (T52, `docs/records/notes/t52-stream-locks.md`): [`transfer`] moves what a descriptor will take or give **now** and
//! runs no handler between the bytes moving and its return; [`wait`] is where handlers run. The caller records the count before it waits.

use alloc::vec::Vec;
use core::ffi::{c_int, c_void};

use stdiocore::Step;

use super::*;

/// What a transfer that moved nothing waits for.
pub(crate) enum Wait {
    /// One object's signals, until a deadline (`u64::MAX`: none).
    On {
        object: u64,
        mask: u32,
        deadline: u64,
        /// The deadline is a terminal's `VTIME`, whose end is the next transfer's to answer, not an error.
        vtime: bool,
    },
    /// `poll` of the descriptor: the kinds with no one object to wait on.
    Poll { fd: c_int, events: i16 },
    /// A file stream's call was interrupted with nothing moved: the handlers are run.
    Interrupted,
}

/// What one stream call keeps of its descriptor between transfers.
#[derive(Default)]
pub(crate) struct State {
    /// The bits of a terminal's read wait, from the look at who may read it.
    wake: u32,
    /// `VTIME`'s end, counted from the call's first transfer.
    vtime: Option<u64>,
}

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const EBADF: c_int = 9;
const EINTR: c_int = 4;
const EIO: c_int = 5;
const EAGAIN: c_int = 11;
const ENOTCONN: c_int = 107;

/// Before a transfer, and before the caller looks at its stream: the terminal's say on a background process, which may run a handler.
pub(crate) fn prepare(fd: c_int, write: bool, st: &mut State) -> Result<(), c_int> {
    if let Some(Entry::Stream(s)) = lookup(fd) {
        if s.tty {
            let h = s.h;
            drop(s); // (a handler may leave by `siglongjmp`)
            st.wake = crate::jobctl::check(h, write)?;
        }
    }
    Ok(())
}

/// Run `f` with no handler run inside it: what it moves is recorded before one can.
fn held<R>(f: impl FnOnce() -> R) -> R {
    crate::sync::taken();
    let r = f();
    crate::sync::given();
    r
}

/// One transfer of `op`'s bytes (a write's `data`, a read's room).
///
/// # Safety
/// `data` is writable for `len` bytes (a read) or readable (a write).
pub(crate) unsafe fn transfer(
    fd: c_int,
    write: bool,
    data: *mut u8,
    len: usize,
    st: &mut State,
) -> Step<Wait, c_int> {
    let _point = crate::cancel::point();
    let Some(entry) = lookup(fd) else {
        return Step::Fail(EBADF);
    };
    let poll = Wait::Poll {
        fd,
        events: if write { POLLOUT } else { POLLIN },
    };
    match entry {
        Entry::Stream(s) => {
            if s.kind
                == if write {
                    Kind::PipeRead
                } else {
                    Kind::PipeWrite
                }
            {
                return Step::Fail(EBADF);
            }
            let (h, pair, tty, gate) = (s.h, s.pair, s.tty, s.flags.gate());
            drop(s);
            if write {
                let iov = [[data as u64, len as u64]];
                match held(|| crate::sig::stream_writev(h, &iov, true, gate.dontwait(true))) {
                    Ok(n) => Step::Moved(n),
                    Err(EAGAIN) if gate.flags() & NONBLOCK == 0 => Step::Would(Wait::On {
                        object: h,
                        mask: rt::abi::signals::WRITABLE
                            | rt::abi::signals::PEER_CLOSED
                            | rt::abi::signals::WRITE_SHUT,
                        deadline: gate.snd_deadline(),
                        vtime: false,
                    }),
                    Err(e) => Step::Fail(e),
                }
            } else {
                let timed = tty
                    && crate::term::TERM_RAWISH.load(Ordering::Relaxed) != 0
                    && crate::term::TERM_VMIN.load(Ordering::Relaxed) == 0;
                let vtime = *st.vtime.get_or_insert_with(|| {
                    rt::sys::clock_get()
                        + u64::from(crate::term::TERM_VTIME.load(Ordering::Relaxed)) * 100
                });
                let r = held(|| read_stream(fd, h, data, len, gate.dontwait(true), pair));
                if r >= 0 {
                    return Step::Moved(r as usize);
                }
                let e = crate::errno::get();
                if e != EAGAIN || gate.flags() & NONBLOCK != 0 {
                    return Step::Fail(e);
                }
                if timed && rt::sys::clock_get() >= vtime {
                    return Step::Moved(0);
                }
                Step::Would(Wait::On {
                    object: h,
                    mask: rt::abi::signals::READABLE
                        | rt::abi::signals::PEER_CLOSED
                        | rt::abi::signals::WRITE_CLOSED
                        | st.wake,
                    deadline: if timed { vtime } else { gate.rcv_deadline() },
                    vtime: timed,
                })
            }
        }
        Entry::Socket(s) => {
            let r = held(|| {
                if write {
                    let iov = [[data as u64, len as u64]];
                    crate::socket::sock_sendv(&s, &iov, true, None)
                } else {
                    let out = core::slice::from_raw_parts_mut(data, len);
                    crate::socket::sock_recv(&s, out, true, None)
                }
            });
            if r >= 0 {
                return Step::Moved(r as usize);
            }
            let e = crate::errno::get();
            // (a connect still under way answers a call that does not wait with ENOTCONN)
            if (e != EAGAIN && e != ENOTCONN) || s.nonblocking() {
                return Step::Fail(e);
            }
            match crate::socket::stream_wait(&s, write) {
                Some((object, mask, deadline)) => Step::Would(Wait::On {
                    object,
                    mask,
                    deadline,
                    vtime: false,
                }),
                None if e == ENOTCONN => Step::Fail(e),
                None => Step::Would(poll),
            }
        }
        Entry::Unix(u) => {
            // (a datagram or sequenced-packet socket: a record goes whole or not at all)
            let r = held(|| {
                let iov = [[data as u64, len as u64]];
                if write {
                    const FLAGS: c_int = crate::socket::MSG_DONTWAIT | crate::socket::MSG_NOSIGNAL;
                    crate::unix::sendv(&u, &iov, FLAGS, None)
                } else {
                    let mut info = crate::unix::UnixInfo::default();
                    crate::unix::recvv(&u, &iov, crate::socket::MSG_DONTWAIT, &mut info)
                }
            });
            if r >= 0 {
                Step::Moved(r as usize)
            } else if crate::errno::get() == EAGAIN && !u.nonblocking() {
                Step::Would(poll)
            } else {
                Step::Fail(crate::errno::get())
            }
        }
        Entry::File(f) => {
            if if write { !f.writable } else { !f.readable } {
                return Step::Fail(EBADF);
            }
            if f.stream == 0 {
                // (a server's call, bounded: handlers are off for it, as for `write` and `read` of this kind)
                let r = held(|| {
                    if write {
                        super::write(fd, data as *const c_void, len)
                    } else {
                        super::read(fd, data as *mut c_void, len)
                    }
                });
                return if r >= 0 {
                    Step::Moved(r as usize)
                } else {
                    Step::Fail(crate::errno::get())
                };
            }
            held(|| f.stream_once(write, data, len))
        }
        Entry::Special(_) | Entry::Epoll(_) => {
            // (an eventfd and its like move whole records or nothing: asked first, so that the call does not wait; a copy, so that a
            // wait another reader makes it has nothing of the caller's in flight)
            let mut p = crate::poll::PollFd {
                fd,
                events: if write { POLLOUT } else { POLLIN },
                revents: 0,
            };
            let ready = held(|| crate::poll::poll(&mut p, 1, 0));
            if ready == 0 {
                return if special_nonblocking(fd) {
                    Step::Fail(EAGAIN)
                } else {
                    Step::Would(poll)
                };
            }
            let mut copy = Vec::new();
            if copy.try_reserve_exact(len).is_err() {
                return Step::Fail(12);
            }
            copy.extend_from_slice(core::slice::from_raw_parts(data, len));
            let r = held(|| {
                if write {
                    super::write(fd, copy.as_ptr() as *const c_void, len)
                } else {
                    super::read(fd, copy.as_mut_ptr() as *mut c_void, len)
                }
            });
            if r < 0 {
                return Step::Fail(crate::errno::get());
            }
            if !write {
                core::ptr::copy_nonoverlapping(copy.as_ptr(), data, (r as usize).min(len));
            }
            Step::Moved(r as usize)
        }
    }
}

fn special_nonblocking(fd: c_int) -> bool {
    matches!(lookup(fd), Some(Entry::Special(s)) if s.nonblock())
}

/// Wait for what a transfer asked for. **Handlers run here.**
pub(crate) fn wait(on: Wait) -> Result<(), c_int> {
    let _point = crate::cancel::point();
    match on {
        Wait::On {
            object,
            mask,
            deadline,
            vtime,
        } => match crate::sig::wait_any(&[(object, mask)], deadline, deadline == u64::MAX) {
            crate::sig::Wait::Ready(_) => Ok(()),
            crate::sig::Wait::Interrupted => Err(EINTR),
            crate::sig::Wait::NoRoom => Err(12),
            crate::sig::Wait::Timeout if vtime => Ok(()),
            // (the call's own `SO_SNDTIMEO` or `SO_RCVTIMEO` ran out)
            crate::sig::Wait::Timeout => Err(EAGAIN),
        },
        Wait::Poll { fd, events } => {
            let mut p = crate::poll::PollFd {
                fd,
                events,
                revents: 0,
            };
            // SAFETY: one `PollFd`.
            if unsafe { crate::poll::poll(&mut p, 1, -1) } < 0 {
                Err(crate::errno::get())
            } else {
                Ok(())
            }
        }
        Wait::Interrupted => {
            if rt::rpc::ran_handlers(rt::abi::status::Status::Interrupted.code()) {
                Ok(())
            } else {
                Err(EINTR)
            }
        }
    }
}

impl File {
    /// One `stream_xfer` at the description's offset (a refused write that the server can make room for is made again).
    ///
    /// # Safety
    /// As [`transfer`].
    unsafe fn stream_once(&self, write: bool, data: *mut u8, len: usize) -> Step<Wait, c_int> {
        let mut room = rt::fs::Room::new();
        let at = rt::abi::stream::AT_SEEK;
        loop {
            let r = rt::sys::stream_xfer(self.stream, write, data, len, at);
            if r.status == rt::abi::status::Status::Interrupted.code() {
                return Step::Would(Wait::Interrupted);
            }
            if r.status != 0 {
                if write {
                    match room.after(self.ch, self.stream, r.status, r.a2, at, len) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => return Step::Fail(stream_err(e.status())),
                    }
                    return Step::Fail(self.write_err(r.status));
                }
                return Step::Fail(stream_err(r.status));
            }
            let k = r.a1.min(len);
            return if write && k == 0 {
                Step::Fail(EIO)
            } else {
                Step::Moved(k)
            };
        }
    }
}
