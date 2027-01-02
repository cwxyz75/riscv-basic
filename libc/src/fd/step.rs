//! A stream's transfers (T52, `docs/records/notes/t52-stream-locks.md`): [`transfer`] moves what a descriptor will take or give **now** and
//! runs no handler between the bytes moving and its return; [`wait`] is where handlers run. The caller records the count before it waits.

use alloc::sync::Arc;
use core::ffi::{c_int, c_void};

use stdiocore::Step;

use super::*;

/// What a transfer that moved nothing waits for.
pub(crate) enum Wait {
    /// Objects' signals, until a deadline (`u64::MAX`: none).
    On {
        items: [(u64, u32); 2],
        count: usize,
        deadline: u64,
        /// The deadline is a terminal's `VTIME`, whose end is the next transfer's to answer, not an error.
        vtime: bool,
    },
    /// A signalfd's, timerfd's or eventfd's read.
    Special(Arc<crate::fdkinds::Special>),
    /// Room in an eventfd's counter ([`State::room`]).
    Room,
    /// A datagram socket with no name to read from yet, until the deadline.
    Named(crate::unix::UnixRef, u64),
    /// A file stream's call was interrupted with nothing moved: the handlers are run.
    Interrupted,
}

fn on(object: u64, mask: u32, deadline: u64) -> Wait {
    Wait::On {
        items: [(object, mask), (0, 0)],
        count: 1,
        deadline,
        vtime: false,
    }
}

/// What one stream call keeps of its descriptor between transfers.
#[derive(Default)]
pub(crate) struct State {
    /// The bits of a terminal's read wait, from the look at who may read it.
    wake: u32,
    /// `VTIME`'s end, counted from the call's first transfer.
    vtime: Option<u64>,
    /// `SO_SNDTIMEO`'s or `SO_RCVTIMEO`'s end: one for the waits between two transfers that move something, as for one `write` or `read`.
    deadline: Option<u64>,
    /// An eventfd write's wait for room, kept across the call's tries: one binding, and counted as stuck so that a read pulses.
    room: Option<crate::fdkinds::Room>,
}

const EBADF: c_int = 9;
const EINTR: c_int = 4;
const EINVAL: c_int = 22;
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
    match transfer_once(fd, write, data, len, st) {
        // (a write that takes none of what it was given and says nothing would be made again for ever)
        Step::Moved(0) if write && len != 0 => Step::Fail(EIO),
        r @ Step::Moved(_) => {
            st.deadline = None;
            st.room = None;
            r
        }
        r => r,
    }
}

///
/// # Safety
/// `data` is writable for `len` bytes (a read) or readable (a write).
unsafe fn transfer_once(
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
                    Err(EAGAIN) if gate.flags() & NONBLOCK == 0 => Step::Would(on(
                        h,
                        rt::abi::signals::WRITABLE
                            | rt::abi::signals::PEER_CLOSED
                            | rt::abi::signals::WRITE_SHUT,
                        *st.deadline.get_or_insert_with(|| gate.snd_deadline()),
                    )),
                    Err(e) => Step::Fail(e),
                }
            } else {
                let timed = tty
                    && crate::term::TERM_RAWISH.load(Ordering::Relaxed) != 0
                    && crate::term::TERM_VMIN.load(Ordering::Relaxed) == 0;
                let vtime = timed.then(|| {
                    *st.vtime.get_or_insert_with(|| {
                        rt::sys::clock_get()
                            + u64::from(crate::term::TERM_VTIME.load(Ordering::Relaxed)) * 100
                    })
                });
                let r = held(|| read_stream(fd, h, data, len, gate.dontwait(true), pair, true));
                if r >= 0 {
                    return Step::Moved(r as usize);
                }
                let e = crate::errno::get();
                if e != EAGAIN || gate.flags() & NONBLOCK != 0 {
                    return Step::Fail(e);
                }
                if vtime.is_some_and(|end| rt::sys::clock_get() >= end) {
                    return Step::Moved(0);
                }
                Step::Would(Wait::On {
                    items: [
                        (
                            h,
                            rt::abi::signals::READABLE
                                | rt::abi::signals::PEER_CLOSED
                                | rt::abi::signals::WRITE_CLOSED
                                | st.wake,
                        ),
                        (0, 0),
                    ],
                    count: 1,
                    deadline: vtime
                        .unwrap_or_else(|| *st.deadline.get_or_insert_with(|| gate.rcv_deadline())),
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
                Some((items, count, deadline)) => Step::Would(Wait::On {
                    items,
                    count,
                    deadline: *st.deadline.get_or_insert(deadline),
                    vtime: false,
                }),
                None => Step::Fail(e),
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
                match crate::unix::stream_wait(&u, write) {
                    Ok(Some((items, count, deadline))) => Step::Would(Wait::On {
                        items,
                        count,
                        deadline: *st.deadline.get_or_insert(deadline),
                        vtime: false,
                    }),
                    // (a write with no peer is refused above, not asked to wait)
                    Ok(None) if !write => {
                        let end = *st
                            .deadline
                            .get_or_insert_with(|| crate::unix::name_deadline(&u));
                        Step::Would(Wait::Named(u, end))
                    }
                    Ok(None) => Step::Fail(ENOTCONN),
                    Err(e) => Step::Fail(e),
                }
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
        Entry::Special(s) => {
            // (whole records or nothing, asked for without a wait)
            let once = || {
                held(|| {
                    if write {
                        s.write_with(core::slice::from_raw_parts(data, len), true)
                    } else {
                        s.read_with(data, len, true)
                    }
                })
            };
            let r = once();
            if r >= 0 {
                return Step::Moved(r as usize);
            }
            let e = crate::errno::get();
            if e != EAGAIN || s.nonblock() {
                return Step::Fail(e);
            }
            if !write {
                return Step::Would(Wait::Special(s));
            }
            if !st.room.as_ref().is_some_and(|r| r.waits_on(&s)) {
                // (made before the next try, so that no room made since is missed)
                st.room = match crate::fdkinds::Room::new(&s) {
                    Ok(w) => Some(w),
                    Err(e) => return Step::Fail(e),
                };
                let r = once();
                if r >= 0 {
                    return Step::Moved(r as usize);
                }
                if crate::errno::get() != EAGAIN {
                    return Step::Fail(crate::errno::get());
                }
            }
            Step::Would(Wait::Room)
        }
        // (reads the end, takes what it is given: nothing waits)
        Entry::Dead(_) => Step::Moved(if write { len } else { 0 }),
        // (an epoll descriptor is neither read nor written)
        Entry::Epoll(_) => Step::Fail(EINVAL),
    }
}

/// Wait for what a transfer asked for. **Handlers run here.**
pub(crate) fn wait(on: Wait, st: &mut State) -> Result<(), c_int> {
    let _point = crate::cancel::point();
    match on {
        Wait::On {
            items,
            count,
            deadline,
            vtime,
        } => match crate::sig::wait_any(&items[..count], deadline, vtime || deadline == u64::MAX) {
            crate::sig::Wait::Ready(_) => Ok(()),
            crate::sig::Wait::Interrupted => Err(EINTR),
            crate::sig::Wait::NoRoom => Err(12),
            crate::sig::Wait::Timeout if vtime => Ok(()),
            // (the call's own `SO_SNDTIMEO` or `SO_RCVTIMEO` ran out)
            crate::sig::Wait::Timeout => Err(EAGAIN),
        },
        Wait::Special(s) => s.wait_readable(),
        Wait::Room => st.room.as_ref().map_or(Ok(()), |r| r.next()),
        Wait::Named(u, deadline) => crate::unix::wait_named(&u, deadline),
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
                        Err(e) => return Step::Fail(errno_of(stream_err(e.status()))),
                    }
                    return Step::Fail(errno_of(self.write_err(r.status)));
                }
                return Step::Fail(errno_of(stream_err(r.status)));
            }
            let k = r.a1.min(len);
            return if write && k == 0 {
                Step::Fail(EIO)
            } else {
                if !write {
                    super::read_probe();
                }
                Step::Moved(k)
            };
        }
    }
}
