//! Sockets and the readiness set, over the C calls: name lookup, TCP connections and listeners, UDP and `epoll`.

use core::ffi::{c_int, c_void};
use core::marker::PhantomData;

use crate::ffi;
use crate::pure::{port_string, EINVAL};
use crate::sys::{check, errno, path, Error, Owned, Result, Stream};

const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EINPROGRESS: i32 = 115;
const EAI_AGAIN: c_int = -3;
const EAI_NONAME: c_int = -2;
const EAI_MEMORY: c_int = -10;
const EAI_SYSTEM: c_int = -11;
const AF_UNIX: c_int = 1;
const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const SOCK_DGRAM: c_int = 2;
const SOCK_NONBLOCK: c_int = 0o4000;
const SOCK_CLOEXEC: c_int = 0o2000000;
const F_DUPFD_CLOEXEC: c_int = 1030;
const SOL_SOCKET: c_int = 1;
const SO_LINGER: c_int = 13;
const SO_RCVTIMEO: c_int = 20;
const SO_SNDTIMEO: c_int = 21;
const SHUT_WR: c_int = 1;
const MSG_NOSIGNAL: c_int = 0x4000;
const SOMAXCONN: c_int = 4096;
const POLLIN: i16 = 1;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLLIN: u32 = 0x001;
const EPOLLOUT: u32 = 0x004;
const EPOLLRDHUP: u32 = 0x2000;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

/// The length of a `struct sockaddr_in`.
const ADDR_LEN: usize = 16;

/// An IPv4 address and port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    pub ip: [u8; 4],
    pub port: u16,
}

impl Address {
    fn to_raw(self) -> [u8; ADDR_LEN] {
        let mut b = [0u8; ADDR_LEN];
        b[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        b[2..4].copy_from_slice(&self.port.to_be_bytes());
        b[4..8].copy_from_slice(&self.ip);
        b
    }

    fn from_raw(b: &[u8; ADDR_LEN]) -> Address {
        Address {
            port: u16::from_be_bytes([b[2], b[3]]),
            ip: [b[4], b[5], b[6], b[7]],
        }
    }
}

/// Why a name did not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupError {
    /// No such name (or not a name).
    NoName,
    /// The server did not answer in time.
    TimedOut,
    /// Any other answer of the resolver.
    Failed,
    /// The call failed (no network, no memory).
    System(Error),
}

/// `getaddrinfo(host, port)`: the first IPv4 address of `host`. `RESOLVER` and `RES_OPTIONS` of the environment are the library's.
pub fn lookup(host: &[u8], port: u16) -> core::result::Result<Address, LookupError> {
    let host = path(host).map_err(LookupError::System)?;
    let service = port_string(port);
    let hints = ffi::AddrInfo {
        ai_flags: 0,
        ai_family: AF_INET,
        ai_socktype: SOCK_STREAM,
        ai_protocol: 0,
        ai_addrlen: 0,
        ai_addr: core::ptr::null_mut(),
        ai_canonname: core::ptr::null_mut(),
        ai_next: core::ptr::null_mut(),
    };
    let mut list: *mut ffi::AddrInfo = core::ptr::null_mut();
    // SAFETY: NUL-terminated strings, hints and room for the list.
    let failed = unsafe {
        ffi::getaddrinfo(
            host.as_ptr().cast(),
            service.as_ptr().cast(),
            &hints,
            &mut list,
        )
    };
    match failed {
        0 => {}
        EAI_AGAIN => return Err(LookupError::TimedOut),
        EAI_NONAME => return Err(LookupError::NoName),
        EAI_MEMORY => return Err(LookupError::System(Error(ENOMEM))),
        EAI_SYSTEM => return Err(LookupError::System(errno())),
        _ => return Err(LookupError::Failed),
    }
    // SAFETY: the list `getaddrinfo` made, read and then freed once.
    unsafe {
        let found = list.as_ref().and_then(|a| {
            let raw = a.ai_addr.cast::<[u8; ADDR_LEN]>().as_ref()?;
            Some(Address::from_raw(raw))
        });
        ffi::freeaddrinfo(list);
        found.ok_or(LookupError::Failed)
    }
}

/// `SO_RCVTIMEO` or `SO_SNDTIMEO` (`ms` of 0 is taken as 1: 0 would mean no time-out).
fn set_timeout(fd: c_int, name: c_int, ms: u64) -> Result<()> {
    let ms = ms.max(1);
    // (`struct timeval`)
    let tv: [i64; 2] = [
        i64::try_from(ms / 1000).unwrap_or(i64::MAX),
        (ms % 1000) as i64 * 1000,
    ];
    // SAFETY: a `struct timeval` of its size.
    check(unsafe {
        ffi::setsockopt(
            fd,
            SOL_SOCKET,
            name,
            tv.as_ptr().cast::<c_void>(),
            core::mem::size_of_val(&tv) as u32,
        )
    })
    .map(drop)
}

fn new_socket(kind: c_int) -> Result<Owned> {
    // SAFETY: a call on numbers.
    check(unsafe { ffi::socket(AF_INET, kind | SOCK_CLOEXEC, 0) }).map(Owned)
}

fn bind_any(fd: c_int, port: u16) -> Result<()> {
    let a = Address { ip: [0; 4], port }.to_raw();
    // SAFETY: an address of its length.
    check(unsafe { ffi::bind(fd, a.as_ptr().cast(), a.len() as u32) }).map(drop)
}

/// A stream socket, close-on-exec as a [`File`](crate::File) is.
#[derive(Debug)]
pub struct Socket(Owned);

impl Socket {
    /// Two connected sockets (`socketpair`, `AF_UNIX`).
    pub fn pair() -> Result<(Socket, Socket)> {
        let mut fds = [0 as c_int; 2];
        // SAFETY: room for the two numbers.
        check(unsafe {
            ffi::socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fds.as_mut_ptr())
        })?;
        Ok((Socket(Owned(fds[0])), Socket(Owned(fds[1]))))
    }

    /// Resolve `host` and connect to `port` over TCP. A name that does not resolve is `EINVAL` (`EAGAIN`, `ENOMEM` or the resolver's `errno` where that
    /// is why).
    pub fn connect(host: &[u8], port: u16) -> Result<Socket> {
        let to = lookup(host, port).map_err(|e| match e {
            LookupError::TimedOut => Error(EAGAIN),
            LookupError::System(e) => e,
            LookupError::NoName | LookupError::Failed => Error(EINVAL),
        })?;
        Socket::connect_to(to, None)
    }

    /// Connect to `to` over TCP, within `ms` milliseconds if given (`EAGAIN` when they pass).
    pub fn connect_to(to: Address, ms: Option<u64>) -> Result<Socket> {
        let s = Socket(new_socket(SOCK_STREAM)?);
        if let Some(ms) = ms {
            set_timeout(s.number(), SO_SNDTIMEO, ms)?;
        }
        let a = to.to_raw();
        // SAFETY: an address of its length.
        match check(unsafe { ffi::connect(s.number(), a.as_ptr().cast(), a.len() as u32) }) {
            Ok(_) => Ok(s),
            Err(Error(EINPROGRESS)) => Err(Error(EAGAIN)),
            Err(e) => Err(e),
        }
    }

    pub fn number(&self) -> i32 {
        (self.0).0
    }

    /// What reads and writes the socket.
    pub fn stream(&self) -> Stream<'_> {
        Stream(self.number(), PhantomData)
    }

    /// `SO_RCVTIMEO`: a read that waits longer fails with `EAGAIN`.
    pub fn set_read_timeout(&self, ms: u64) -> Result<()> {
        set_timeout(self.number(), SO_RCVTIMEO, ms)
    }

    /// `SO_SNDTIMEO`.
    pub fn set_write_timeout(&self, ms: u64) -> Result<()> {
        set_timeout(self.number(), SO_SNDTIMEO, ms)
    }

    /// `send(2)` with `MSG_NOSIGNAL`: a peer that is gone is `EPIPE`, no signal.
    pub fn send(&self, bytes: &[u8]) -> Result<usize> {
        // SAFETY: `bytes` is readable for its length.
        let n = unsafe {
            ffi::send(
                self.number(),
                bytes.as_ptr().cast(),
                bytes.len(),
                MSG_NOSIGNAL,
            )
        };
        usize::try_from(n).map_err(|_| errno())
    }

    /// [`send`](Socket::send) until every byte is taken.
    pub fn send_all(&self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let n = self.send(bytes)?;
            bytes = bytes.get(n..).unwrap_or(&[]);
        }
        Ok(())
    }

    /// `shutdown(SHUT_WR)`: the peer reads the end of the stream.
    pub fn shutdown_write(&self) -> Result<()> {
        // SAFETY: a call on numbers.
        check(unsafe { ffi::shutdown(self.number(), SHUT_WR) }).map(drop)
    }

    /// Let the close of this socket be a reset (`SO_LINGER` of no time), so that the peer never takes what it has for the whole.
    pub fn abort_on_close(&self) -> Result<()> {
        // (`struct linger`)
        let l: [c_int; 2] = [1, 0];
        // SAFETY: a `struct linger` of its size.
        check(unsafe {
            ffi::setsockopt(
                self.number(),
                SOL_SOCKET,
                SO_LINGER,
                l.as_ptr().cast(),
                core::mem::size_of_val(&l) as u32,
            )
        })
        .map(drop)
    }
}

/// How long a bind waits for a network stack that does not answer (`EAGAIN`), in milliseconds; a socket it bound keeps this as its `SO_SNDTIMEO`.
const BIND_MS: u64 = 5000;

/// A TCP socket that listens, on which `accept` does not wait (an [`EventSet`] says when it will not).
#[derive(Debug)]
pub struct Listener(Owned);

impl Listener {
    /// Listen on `port` (0: any) of every address, with the largest backlog.
    pub fn bind(port: u16) -> Result<Listener> {
        let s = new_socket(SOCK_STREAM | SOCK_NONBLOCK)?;
        set_timeout(s.0, SO_SNDTIMEO, BIND_MS)?;
        bind_any(s.0, port)?;
        // SAFETY: a call on numbers.
        check(unsafe { ffi::listen(s.0, SOMAXCONN) })?;
        Ok(Listener(s))
    }

    pub fn number(&self) -> i32 {
        (self.0).0
    }

    /// The port it listens on.
    pub fn port(&self) -> Result<u16> {
        let mut a = [0u8; ADDR_LEN];
        let mut len = a.len() as u32;
        // SAFETY: room for an address of that length.
        check(unsafe { ffi::getsockname(self.number(), a.as_mut_ptr().cast(), &mut len) })?;
        Ok(Address::from_raw(&a).port)
    }

    /// A connection that waits, on which no call waits either; `EAGAIN` if there is none.
    pub fn accept(&self) -> Result<Socket> {
        // SAFETY: no address is asked for.
        check(unsafe {
            ffi::accept4(
                self.number(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                SOCK_NONBLOCK | SOCK_CLOEXEC,
            )
        })
        .map(|fd| Socket(Owned(fd)))
    }

    /// A second descriptor of the same listener, which an [`EventSet`] registers beside the first.
    pub fn duplicate(&self) -> Result<Listener> {
        // SAFETY: a call on numbers.
        check(unsafe { ffi::fcntl(self.number(), F_DUPFD_CLOEXEC, 0) })
            .map(|fd| Listener(Owned(fd)))
    }
}

/// A UDP socket.
#[derive(Debug)]
pub struct UdpSocket(Owned);

impl UdpSocket {
    /// Bound to `port` (0: any). A port below 1024 needs `/svc/net-priv` in the program's view (`EACCES`).
    pub fn bind(port: u16) -> Result<UdpSocket> {
        let s = new_socket(SOCK_DGRAM)?;
        set_timeout(s.0, SO_SNDTIMEO, BIND_MS)?;
        bind_any(s.0, port)?;
        Ok(UdpSocket(s))
    }

    /// The next datagram, with who sent it; `None` if `ms` milliseconds pass with none.
    pub fn recv_from(&self, buf: &mut [u8], ms: u32) -> Result<Option<(usize, Address)>> {
        let mut p = ffi::PollFd {
            fd: (self.0).0,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: one `pollfd`.
        let ready =
            check(unsafe { ffi::poll(&mut p, 1, c_int::try_from(ms).unwrap_or(c_int::MAX)) })?;
        if ready == 0 {
            return Ok(None);
        }
        let mut a = [0u8; ADDR_LEN];
        let mut len = a.len() as u32;
        // SAFETY: `buf` is writable for its length, and there is room for an address.
        let n = unsafe {
            ffi::recvfrom(
                (self.0).0,
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                a.as_mut_ptr().cast(),
                &mut len,
            )
        };
        let n = usize::try_from(n).map_err(|_| errno())?;
        Ok(Some((n, Address::from_raw(&a))))
    }

    pub fn send_to(&self, bytes: &[u8], to: Address) -> Result<usize> {
        let a = to.to_raw();
        // SAFETY: `bytes` is readable for its length, and the address for its.
        let n = unsafe {
            ffi::sendto(
                (self.0).0,
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
                a.as_ptr().cast(),
                a.len() as u32,
            )
        };
        usize::try_from(n).map_err(|_| errno())
    }
}

/// What an [`EventSet`] waits for on a descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interest(u32);

impl Interest {
    /// Something to read (a connection to accept, on a listener), or the peer's end.
    pub const READ: Interest = Interest(EPOLLIN | EPOLLRDHUP);
    /// Room to write.
    pub const WRITE: Interest = Interest(EPOLLOUT);

    /// Report once, then not until [`EventSet::modify`] (`EPOLLONESHOT`).
    pub const fn once(self) -> Interest {
        Interest(self.0 | EPOLLONESHOT)
    }

    /// Report changes, not states (`EPOLLET`).
    pub const fn edge(self) -> Interest {
        Interest(self.0 | EPOLLET)
    }
}

/// The key of one report of an [`EventSet::wait`].
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Event(ffi::EpollEvent);

impl Event {
    pub const EMPTY: Event = Event(ffi::EpollEvent { events: 0, data: 0 });

    pub fn key(&self) -> u64 {
        self.0.data
    }
}

/// A set of descriptors to wait on (`epoll`).
#[derive(Debug)]
pub struct EventSet(Owned);

impl EventSet {
    pub fn new() -> Result<EventSet> {
        // SAFETY: a call on a number.
        check(unsafe { ffi::epoll_create1(EPOLL_CLOEXEC) }).map(|fd| EventSet(Owned(fd)))
    }

    fn control(&self, op: c_int, fd: i32, interest: Interest, key: u64) -> Result<()> {
        let mut e = ffi::EpollEvent {
            events: interest.0,
            data: key,
        };
        // SAFETY: one `epoll_event`.
        check(unsafe { ffi::epoll_ctl((self.0).0, op, fd, &mut e) }).map(drop)
    }

    pub fn add(&self, fd: i32, interest: Interest, key: u64) -> Result<()> {
        self.control(EPOLL_CTL_ADD, fd, interest, key)
    }

    pub fn modify(&self, fd: i32, interest: Interest, key: u64) -> Result<()> {
        self.control(EPOLL_CTL_MOD, fd, interest, key)
    }

    /// The reports there are, at most `events.len()`, waiting `ms` milliseconds for the first (`None`: for ever). A signal ends the wait with none.
    pub fn wait(&self, events: &mut [Event], ms: Option<u64>) -> usize {
        let ms = ms.map_or(-1, |ms| c_int::try_from(ms).unwrap_or(c_int::MAX));
        let max = c_int::try_from(events.len()).unwrap_or(c_int::MAX);
        // SAFETY: `Event` is an `epoll_event`, and there is room for `max`.
        let n = unsafe { ffi::epoll_wait((self.0).0, events.as_mut_ptr().cast(), max, ms) };
        usize::try_from(n).unwrap_or(0)
    }
}
