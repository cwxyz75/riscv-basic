//! The descriptor bundle in the C library (DSC2, OD428; S4-SPEC, the amendment of 2026-12-20 (second)): how a program that starts another gives it its
//! open descriptions, and how the program started takes them. The records and their rules are `fdbundle`'s; this module is the two ends.
//!
//! **Sending** ([`send`]): the descriptors that cross (every one open with its close-on-exec bit clear: [`crate::fd::Passing`]) are grouped by description, so
//! a description at several numbers is one record; each description gives the handles it holds as **duplicates with the rights it has**, a file a new
//! connection of its own and a duplicate of its stream (the offset and the append mode are the stream's, shared); the records are written into a channel the
//! sender made, with the capacity they need, which the sender then lets go of: the bundle is whole before the new program runs, nobody waits for it, and the
//! shell and the launcher, which pass the other end on as the role `Descriptors`, never read it. A network socket is a record of its own (SKT3): the handles of its endpoint, duplicated, and the description event of its flags; the program started holds the same objects at the stack.
//!
//! **Receiving** ([`receive`]): before `main` the new program reads the channel to its end (the last message and the closed peer) and installs what is in it
//! at the numbers the records name, **over** the standard streams the startup message gave. A record that is refused (the decoder's rules, or a handle that
//! cannot be used) loses its handles and nothing else. Epoll registrations are made last, when the descriptors they name are there; one whose descriptor did
//! not come is dropped, as its close would have dropped it.

use crate::descflags::NONBLOCK;
use crate::fd::{self, Entry, Passing};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_int;
use fdbundle::{flags as bf, Body, Decoder, Reg, Way, Writer};
use rt::abi::rights::Rights;
use rt::abi::signals;
use rt::sys;
use sockshim::Kind;

/// What the cost of a message in the channel's queue is beyond its bytes: an upper bound of the kernel's per-message overhead, and of what each handle
/// costs (`kcore::ipc::MSG_OVERHEAD` and `HANDLE_COST`; the capacity is a limit, and charges nothing, so a generous one costs nothing).
const MSG_COST: usize = 1024;
const HANDLE_COST: usize = 32;
/// The least capacity worth setting (the kernel's floor is one maximum message with its handles, about 72 KiB).
const CAPACITY_FLOOR: usize = 256 * 1024;

fn error(e: fdbundle::Error) -> c_int {
    match e {
        fdbundle::Error::NoMemory => 12,
        fdbundle::Error::TooBig => 36, // ENAMETOOLONG: a path that no record can hold
        fdbundle::Error::Invalid => 22,
    }
}

/// The handles made for a bundle, closed unless it is sent.
struct Made(Vec<u64>);

impl Made {
    fn dup(&mut self, h: u64, rights: u32) -> Result<u64, c_int> {
        let d = sys::handle_duplicate(h, rights);
        if d.status != 0 {
            // (a handle the program holds and cannot duplicate, or no room for one: the start is refused whole, as a stream that cannot be given is)
            return Err(
                if d.status == rt::abi::status::Status::AccessDenied.code() {
                    13
                } else {
                    12
                },
            );
        }
        self.keep(d.a1 as u64)
    }

    fn keep(&mut self, h: u64) -> Result<u64, c_int> {
        if self.0.try_reserve(1).is_err() {
            sys::handle_close(h);
            return Err(12);
        }
        self.0.push(h);
        Ok(h)
    }

    fn close(self) {
        for h in self.0 {
            sys::handle_close(h);
        }
    }
}

/// The identity of a description, or `None` for a kind the bundle does not carry.
fn identity(e: &Entry) -> Option<usize> {
    Some(match e {
        Entry::Stream(a) => Arc::as_ptr(a) as *const () as usize,
        Entry::File(a) => Arc::as_ptr(a) as *const () as usize,
        Entry::Epoll(a) => Arc::as_ptr(a) as *const () as usize,
        Entry::Special(a) => Arc::as_ptr(a) as *const () as usize,
        Entry::Socket(a) => Arc::as_ptr(a) as *const () as usize,
        Entry::Unix(a) => Arc::as_ptr(a) as *const () as usize,
    })
}

struct Group {
    entry: Entry,
    numbers: Vec<u32>,
}

/// The flag bits of an eventfd, a timerfd or a signalfd for a record, and a duplicate of its description event (made now, if it was not yet).
fn special_flags(sp: &crate::fdkinds::Special, made: &mut Made) -> Result<(u32, u64), c_int> {
    sp.share()?;
    let own = made.dup(sp.event().ok_or(12)?, Rights::SAME.0)?;
    Ok((
        bf::SHARED | if sp.nonblock() { bf::NONBLOCK } else { 0 },
        own,
    ))
}

/// The records of one description. The handles it made are in `made`.
fn describe(
    g: &Group,
    made: &mut Made,
    w: &mut Writer,
    appends: &mut Vec<Arc<fd::File>>,
) -> Result<(), c_int> {
    match &g.entry {
        Entry::Stream(s) => {
            let h = made.dup(s.h, fd::rights_for_child(s.h, s.kind))?;
            // (the flags the other process will share with this one: the description's event goes with it)
            s.share()?;
            let ev = made.dup(s.flags.event().ok_or(12)?, Rights::SAME.0)?;
            let now = s.flags.flags();
            let mut flags = bf::SHARED;
            for (on, bit) in [
                (s.tty, bf::PIPE_TTY),
                (s.pair, bf::PIPE_PAIR),
                (now & NONBLOCK != 0, bf::NONBLOCK),
            ] {
                if on {
                    flags |= bit;
                }
            }
            let way = match s.kind {
                Kind::PipeRead => Way::Read,
                Kind::PipeWrite => Way::Write,
                _ => Way::Duplex,
            };
            w.description(flags, &g.numbers, &Body::Pipe { way }, &[h, ev])
                .map_err(error)
        }
        Entry::File(f) if f.vmo != 0 => {
            // (a memfd has no server: its VMO, which carries its size and its seals for every holder, and a duplicate of the stream, whose offset the two share)
            let vmo = made.dup(f.vmo, Rights::SAME.0)?;
            let stream = made.dup(f.stream, Rights::SAME.0)?;
            w.description(0, &g.numbers, &Body::Memfd, &[vmo, stream])
                .map_err(error)
        }
        Entry::File(f) => {
            // (a connection of its own, as a started program has always had; and, for a file with a stream, a duplicate of the same stream, whose offset and
            // append mode the two share. A file with no stream is written at its end from then on, by both sides: a writer's position is not shared)
            let clone = |r: u32| fd::conn(f.ch).clone_conn_bare(r).map_err(|e| e.status());
            // (a directory's keeps EXECUTE where it has it)
            let c = if f.directory {
                fd::with_execute(f.rights(), clone)
            } else {
                clone(f.rights())
            }
            .map_err(fd::errno_of)?;
            let conn = made.keep(c.ch)?;
            let mut hs = [conn, 0];
            let mut n = 1;
            if f.stream != 0 {
                hs[1] = made.dup(f.stream, Rights::SAME.0)?;
                n = 2;
            }
            let mut flags = 0;
            if f.readable {
                flags |= bf::FILE_READ;
            }
            if f.writable {
                flags |= bf::FILE_WRITE;
            }
            if f.directory {
                flags |= bf::FILE_DIRECTORY;
            }
            let off = if f.stream == 0 {
                if f.writable {
                    if appends.try_reserve(1).is_err() {
                        return Err(12);
                    }
                    if let Entry::File(a) = &g.entry {
                        appends.push(a.clone());
                    }
                    flags |= bf::FILE_APPEND;
                }
                f.with_pos(|p| *p)
            } else {
                0
            };
            let path = f.path.as_ref().map(|p| pathres::join_abs(p));
            w.description(
                flags,
                &g.numbers,
                &Body::File {
                    off,
                    path: path.as_deref(),
                },
                &hs[..n],
            )
            .map_err(error)
        }
        Entry::Special(sp) => match sp.view() {
            crate::fdkinds::View::Event {
                event,
                page,
                semaphore,
            } => {
                let ev = made.dup(event, Rights::SAME.0)?;
                let vmo = crate::compat::mapping_vmo_dup(page).ok_or(12)?;
                let vmo = made.keep(vmo)?;
                let (mut flags, own) = special_flags(sp, made)?;
                if semaphore {
                    flags |= bf::EVENT_SEMAPHORE;
                }
                w.description(flags, &g.numbers, &Body::Event, &[ev, vmo, own])
                    .map_err(error)
            }
            crate::fdkinds::View::Timer { timer, clock } => {
                let t = made.dup(timer, Rights::SAME.0)?;
                let (flags, own) = special_flags(sp, made)?;
                w.description(flags, &g.numbers, &Body::Timer { clock }, &[t, own])
                    .map_err(error)
            }
            crate::fdkinds::View::Pid { handle, pid, koid } => {
                let (mut flags, own) = special_flags(sp, made)?;
                let mut hs = [0u64; 2];
                let mut n = 0;
                if handle != 0 {
                    hs[0] = made.dup(handle, Rights::SAME.0)?;
                    n = 1;
                } else {
                    flags |= bf::PID_ENDED;
                }
                hs[n] = own;
                w.description(
                    flags,
                    &g.numbers,
                    &Body::Pid {
                        pid: pid as u32,
                        koid,
                    },
                    &hs[..n + 1],
                )
                .map_err(error)
            }
            crate::fdkinds::View::Signal { mask } => {
                let (flags, own) = special_flags(sp, made)?;
                w.description(flags, &g.numbers, &Body::Signal { mask }, &[own])
                    .map_err(error)
            }
        },
        Entry::Epoll(_) => w
            .description(0, &g.numbers, &Body::Epoll, &[])
            .map_err(error),
        Entry::Socket(sock) => {
            // (the flags are the description's, shared with the program started; the endpoint's handles are duplicates with the rights they have: the program holds the same
            // objects, the stack's record of them is the one for both)
            sock.share()?;
            let c = sock.carry();
            let ev = made.dup(sock.flags_event().ok_or(12)?, Rights::SAME.0)?;
            let mut hs = [0u64; 3];
            let n = c.body.kind.handles();
            for (i, h) in c.handles[..n].iter().enumerate() {
                hs[i] = made.dup(*h, Rights::SAME.0)?;
            }
            hs[n] = ev;
            w.description(
                c.flags | bf::SHARED,
                &g.numbers,
                &Body::Socket(c.body),
                &hs[..n + 1],
            )
            .map_err(error)
        }
        Entry::Unix(u) => {
            // (a description that can still change is given its record first, and the receiver holds the record's handle too, D31)
            u.cross()?;
            let d = u.describe();
            let n = fdbundle::unix_role_handles(d.role & !fdbundle::UNIX_RECORD).ok_or(22)?;
            let mut hs: Vec<u64> = Vec::new();
            hs.try_reserve(4).map_err(|_| 12)?;
            for &h in &d.handles[..n] {
                hs.push(made.dup(h, Rights::SAME.0)?);
            }
            if d.role & fdbundle::UNIX_RECORD != 0 {
                hs.push(made.dup(u.record_handle(), Rights::SAME.0)?);
            }
            let ev = made.dup(u.flag_event().ok_or(12)?, Rights::SAME.0)?;
            hs.push(ev);
            let (nb, srd, swr) = u.flag_bits();
            let mut flags = bf::SHARED;
            for (on, bit) in [
                (nb, bf::NONBLOCK),
                (srd, bf::UNIX_SHUT_RD),
                (swr, bf::UNIX_SHUT_WR),
            ] {
                if on {
                    flags |= bit;
                }
            }
            let local = unixshim::format_sockaddr_un(&d.local);
            let peer = d.peer.as_ref().map(unixshim::format_sockaddr_un);
            w.description(
                flags,
                &g.numbers,
                &Body::Unix {
                    ty: u.ty().socket_type() as u8,
                    role: d.role,
                    local: &local,
                    peer: peer.as_deref(),
                    opts: u.opts(),
                },
                &hs,
            )
            .map_err(error)
        }
    }
}

/// Make the bundle for `p`: the end of a channel that holds it, for the request that starts the program to carry (the caller closes it if the request
/// does not leave), (empty when nothing crosses: the program then has no descriptor at all, not even the standard streams the startup message names). Every handle this made is closed again on an error, and `p`'s own connection of the working directory is
/// taken into the bundle or closed with `p`.
pub(crate) fn send(p: &mut Passing) -> Result<u64, c_int> {
    let mut groups: Vec<Group> = Vec::new();
    let mut by_ptr: BTreeMap<usize, usize> = BTreeMap::new();
    for (n, e) in &p.entries {
        let (Some(key), Ok(n)) = (identity(e), u32::try_from(*n)) else {
            continue;
        };
        if n >= fdbundle::MAX_NUMBER {
            continue;
        }
        match by_ptr.get(&key) {
            Some(&i) => groups[i].numbers.push(n),
            None => {
                by_ptr.insert(key, groups.len());
                groups.push(Group {
                    entry: e.clone(),
                    numbers: alloc::vec![n],
                });
            }
        }
    }
    let mut made = Made(Vec::new());
    let mut w = Writer::new();
    let mut appends: Vec<Arc<fd::File>> = Vec::new();
    let built = (|| -> Result<(), c_int> {
        for g in &groups {
            describe(g, &mut made, &mut w, &mut appends)?;
        }
        // (the registrations of each epoll set, after every description: they name descriptors the receiver has made by then)
        for g in &groups {
            let Entry::Epoll(set) = &g.entry else {
                continue;
            };
            let regs: Vec<Reg> = crate::poll::registrations(set)
                .into_iter()
                .filter(|&(fd, uid, _, _)| {
                    u32::try_from(fd).is_ok()
                        && p.entries
                            .binary_search_by_key(&(fd as usize), |(n, _)| *n)
                            .ok()
                            .is_some_and(|i| {
                                let e = &p.entries[i].1;
                                matches!(
                                    e,
                                    Entry::Stream(_)
                                        | Entry::Special(_)
                                        | Entry::Socket(_)
                                        | Entry::Unix(_)
                                ) && e.uid() == uid
                            })
                })
                .map(|(fd, _, events, data)| Reg {
                    fd: fd as u32,
                    events,
                    data,
                })
                .collect();
            w.epoll_regs(g.numbers[0], &regs).map_err(error)?;
        }
        if let Some((path, h)) = p.cwd.take() {
            made.keep(h)?;
            w.cwd(&path, h).map_err(error)?;
        }
        if let Some(k) = &p.keep {
            // (who listens: each listening socket that crosses takes its registration with it, once whatever its numbers)
            let mut sent: Vec<u64> = Vec::new();
            for (n, e) in &p.entries {
                let (Entry::Unix(u), Ok(at)) = (e, u32::try_from(*n)) else {
                    continue;
                };
                let life = u.life();
                if life == 0 || at >= fdbundle::MAX_NUMBER || sent.contains(&life) {
                    continue;
                }
                sent.try_reserve(1).map_err(|_| 12)?;
                sent.push(life);
                let h = made.dup(life, Rights::SAME.0)?;
                w.process(&Body::Listening { at }, &[h]).map_err(error)?;
            }
            let body = Body::Kept {
                blocked: k.blocked,
                ignored: k.ignored,
                umask: k.umask,
            };
            w.process(&body, &[]).map_err(error)?;
            fd::locks::pass(&k.release, &mut |h| made.dup(h, Rights::SAME.0), &mut w)?;
        }
        if let Some((value, period)) = p.alarm {
            w.alarm(value, period).map_err(error)?;
        }
        for (at, f) in &p.walls {
            let body = Body::TimerWall {
                at: *at,
                generation: f.under.generation,
                offset: f.under.offset,
                ppb: f.under.ppb,
                period: f.period,
                cancel_on_set: f.cancel_on_set,
                cancelled: f.cancelled,
                next: f.next.map_or(0, |n| n.max(1)),
            };
            w.process(&body, &[]).map_err(error)?;
        }
        Ok(())
    })();
    if let Err(e) = built {
        made.close();
        return Err(e);
    }
    let msgs = match w.finish() {
        Ok(m) => m,
        Err(e) => {
            made.close();
            return Err(error(e));
        }
    };
    let cost: usize = msgs
        .iter()
        .map(|m| m.bytes.len() + MSG_COST + HANDLE_COST * m.handles.len())
        .sum();
    let c = sys::channel_create();
    if c.status != 0 {
        made.close();
        return Err(24);
    }
    let (ours, theirs) = (c.a1 as u64, c.a2 as u64);
    // (the queue is the end we pass on: it is that program's, and what it holds is charged there; it needs room for all of the bundle at once)
    if sys::channel_set_capacity(theirs, cost.max(CAPACITY_FLOOR) as u64).status != 0 {
        sys::handle_close(ours);
        sys::handle_close(theirs);
        made.close();
        return Err(12);
    }
    for (i, m) in msgs.iter().enumerate() {
        let r = sys::channel_write(
            ours,
            m.bytes.as_ptr(),
            m.bytes.len(),
            m.handles.as_ptr(),
            m.handles.len(),
        );
        if r.status != 0 {
            // (what was written is in the queue, and goes when both ends do; what was not is still ours)
            sys::handle_close(ours);
            sys::handle_close(theirs);
            for m in &msgs[i..] {
                for &h in &m.handles {
                    sys::handle_close(h);
                }
            }
            return Err(12);
        }
    }
    sys::handle_close(ours);
    p.appends = appends;
    Ok(theirs)
}

/// A bundle of the messages `msgs`, in order: the end of a new channel that holds them, for a receiver (the copy a `MSG_PEEK` of rights makes of a bundle, whose queue is its own,
/// OD466 (2)). The handles of `msgs` are the channel's once this returns `Ok`; on an error they are closed here.
pub(crate) fn seal(msgs: &[fdbundle::Message]) -> Result<u64, c_int> {
    let fail = |e: c_int| {
        for m in msgs {
            for &h in &m.handles {
                sys::handle_close(h);
            }
        }
        Err(e)
    };
    let c = sys::channel_create();
    if c.status != 0 {
        return fail(24);
    }
    let (ours, theirs) = (c.a1 as u64, c.a2 as u64);
    let cost: usize = msgs
        .iter()
        .map(|m| m.bytes.len() + MSG_COST + HANDLE_COST * m.handles.len())
        .sum();
    if sys::channel_set_capacity(theirs, cost.max(CAPACITY_FLOOR) as u64).status != 0 {
        sys::handle_close(ours);
        sys::handle_close(theirs);
        return fail(12);
    }
    for (i, m) in msgs.iter().enumerate() {
        let r = sys::channel_write(
            ours,
            m.bytes.as_ptr(),
            m.bytes.len(),
            m.handles.as_ptr(),
            m.handles.len(),
        );
        if r.status != 0 {
            // (the messages before this one were written: their handles are the channel's, and close with it)
            sys::handle_close(ours);
            sys::handle_close(theirs);
            for later in &msgs[i..] {
                for &h in &later.handles {
                    sys::handle_close(h);
                }
            }
            return Err(12);
        }
    }
    sys::handle_close(ours);
    Ok(theirs)
}

/// What the start has to do last.
enum Later {
    Regs(u32, Vec<Reg>),
    Cwd(Vec<u8>, u64),
    Alarm(u64, u64),
    Listening(u32, u64),
    /// What turns the timerfd at a number; its handle is filled in once that is installed.
    Wall(u32, crate::ptimer::Fd),
}

/// Where a bundle's descriptions go: a started program's own table at the numbers the records name, or (SCM_RIGHTS, SKT8) a table of the receive's own, whose numbers are the
/// positions in the message and from which the receiver installs at the lowest free numbers.
trait Sink {
    fn install(&mut self, n: u32, e: Entry);
    fn find(&self, n: u32) -> Option<Entry>;
    /// A start's bundle: it may carry registrations of epoll sets and the working directory. Rights carry neither.
    fn inherits(&self) -> bool;
}

struct Inherit;

impl Sink for Inherit {
    fn install(&mut self, n: u32, e: Entry) {
        fd::install_inherited(n as usize, e);
    }
    fn find(&self, n: u32) -> Option<Entry> {
        fd::lookup_raw(n as c_int)
    }
    fn inherits(&self) -> bool {
        true
    }
}

/// The descriptions of a bundle that came over a socket, at most `SCM_MAX_FD` (what a sender may send): a further one is dropped (its handles close) and `over` says so.
struct Collect(BTreeMap<u32, Entry>, bool);

impl Sink for Collect {
    fn install(&mut self, n: u32, e: Entry) {
        if self.0.len() >= unixshim::rights::SCM_MAX_FD && !self.0.contains_key(&n) {
            self.1 = true;
            return;
        }
        self.0.insert(n, e);
    }
    fn find(&self, n: u32) -> Option<Entry> {
        self.0.get(&n).cloned()
    }
    fn inherits(&self) -> bool {
        false
    }
}

/// The most messages a received bundle is read for (a description's record is one message at most, and a few more are the decoder's own).
pub(crate) const RIGHTS_MAX_MESSAGES: usize = unixshim::rights::SCM_MAX_FD + 8;

/// Read the bundle `h` to its end into `sink`. `rights`: the bundle came from another program over a socket, so it is not waited for (its sender may keep its end open; a bundle of
/// ours is complete and closed before it is sent) and what cannot be read is the end of it. Closes `h`.
fn drain(h: u64, rights: bool, sink: &mut dyn Sink, later: &mut Vec<Later>, have_cwd: &mut bool) {
    let mut bytes: Vec<u8> = Vec::new();
    if bytes
        .try_reserve_exact(fdbundle::MAX_MESSAGE_BYTES)
        .is_err()
    {
        sys::handle_close(h);
        return;
    }
    bytes.resize(fdbundle::MAX_MESSAGE_BYTES, 0);
    let mut dec = Decoder::new();
    // (a bundle of ours is read to its end; one from another program, whose sender may go on writing, is read for as many messages as a bundle of `SCM_MAX_FD` descriptions
    // takes, and the rest is closed unread)
    let mut messages = 0usize;
    loop {
        if rights {
            messages += 1;
            if messages > RIGHTS_MAX_MESSAGES {
                break;
            }
        }
        let mut handles = [0u64; fdbundle::MAX_MESSAGE_HANDLES];
        let r = sys::channel_read(
            h,
            bytes.as_mut_ptr(),
            bytes.len(),
            handles.as_mut_ptr(),
            handles.len(),
        );
        if r.status == 0 {
            let (nb, nh) = (r.a1.min(bytes.len()), r.a2.min(handles.len()));
            dec.message(
                &bytes[..nb],
                &handles[..nh],
                &mut |e| take(e, later, have_cwd, &mut *sink),
                &mut |h| {
                    sys::handle_close(h);
                },
            );
            continue;
        }
        if r.status == rt::abi::status::Status::ShouldWait.code() && !rights {
            // (the sender left its end before the program began: this waits for nothing but a message that is there or the end)
            let w = sys::object_wait(h, signals::READABLE | signals::PEER_CLOSED, u64::MAX);
            if w.status == 0 {
                continue;
            }
        }
        // (the end of the channel: the peer is closed and the queue empty. Any other answer, no room for the handles or the message, is a program that cannot have
        // what it was given, and does not run with part of it)
        if !rights && r.status != rt::abi::status::Status::PeerClosed.code() {
            crate::compat::_exit(rt::startup::EXIT_BAD_STARTUP);
        }
        break;
    }
    sys::handle_close(h);
}

/// The timers an `exec` hands over, which [`Timers::start`] makes the program's once the process server has heard of it. They start the signal
/// thread, which listens to the server only if the connection is known when it starts.
#[derive(Default)]
pub(crate) struct Timers(Vec<Later>);

impl Timers {
    pub(crate) fn start(self) {
        for l in self.0 {
            match l {
                Later::Alarm(value, period) => crate::ptimer::alarm_inherit(value, period),
                Later::Wall(at, mut f) => {
                    if let Some(Entry::Special(sp)) = fd::lookup_raw(at as c_int) {
                        if let Some(handle) = crate::fdkinds::timer_handle(&sp) {
                            f.handle = handle;
                            crate::ptimer::fd_adopt(f);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Read the bundle `h` to its end and make what it holds the program's descriptors. Closes `h`. Returns whether the bundle gave the working directory (which
/// the startup message's own, if any, is then not), and the timers it gave.
pub(crate) fn receive(h: u64) -> (bool, Timers) {
    let mut later: Vec<Later> = Vec::new();
    let mut have_cwd = false;
    drain(h, false, &mut Inherit, &mut later, &mut have_cwd);
    let mut cwd = false;
    let mut timers = Timers::default();
    for l in later {
        match l {
            Later::Regs(set, regs) => {
                let Some(Entry::Epoll(s)) = fd::lookup(set as c_int) else {
                    continue;
                };
                for r in regs {
                    // (a registration whose descriptor did not come is dropped, as a close drops it)
                    let Some(target) = i32::try_from(r.fd).ok().and_then(fd::lookup) else {
                        continue;
                    };
                    let _ = crate::poll::restore(&s, r.fd as c_int, target, r.events, r.data);
                }
            }
            Later::Cwd(path, h) => {
                fd::adopt_cwd(h, &path);
                cwd = true;
            }
            // (with no room to keep it, it is not armed: as when its arming is refused)
            t @ (Later::Alarm(..) | Later::Wall(..)) => {
                if timers.0.try_reserve(1).is_ok() {
                    timers.0.push(t);
                }
            }
            Later::Listening(at, life) => match fd::unix_of(at as c_int) {
                Some(u) => u.adopt_life(life),
                None => {
                    sys::handle_close(life);
                }
            },
        }
    }
    (cwd, timers)
}

/// The descriptors of a bundle that came over a socket (`SCM_RIGHTS`, SKT8), installed at the lowest free numbers in the order they were sent, close-on-exec if `cloexec`
/// (`MSG_CMSG_CLOEXEC`): as many as a control buffer of `room` bytes holds. The numbers, and whether some were cut (`MSG_CTRUNC`: too few fit, or no number was free). The bundle comes
/// from a program that is not this one: a record it does not understand is refused as at a start, and one that no right can give (the working directory, an epoll set's
/// registrations) is refused too. Closes `h`, and with it every handle that was not installed.
pub(crate) fn receive_rights(h: u64, room: usize, cloexec: bool) -> (Vec<c_int>, bool) {
    let mut later: Vec<Later> = Vec::new();
    let mut have_cwd = false;
    let mut got = Collect(BTreeMap::new(), false);
    drain(h, true, &mut got, &mut later, &mut have_cwd);
    let have = got.0.len();
    let plan = unixshim::rights::plan_control(room, have);
    let mut fds: Vec<c_int> = Vec::new();
    if fds.try_reserve_exact(plan.fit).is_err() {
        return (fds, true);
    }
    let mut cut = plan.truncated || got.1;
    for (i, (_, e)) in core::mem::take(&mut got.0).into_iter().enumerate() {
        if i >= plan.fit {
            // (it is dropped, and its handles go with it)
            continue;
        }
        match fd::install_cx(e, cloexec) {
            Ok(n) => fds.push(n),
            Err(_) => {
                // (no number is free: the rest are cut, as Linux's `scm_detach_fds` cuts them)
                cut = true;
                break;
            }
        }
    }
    (fds, cut)
}

/// A description of one of the three kinds that takes the event of the flags its sender shares (one that cannot be taken is closed, and the record's own
/// flag bits stand).
fn special(sp: Arc<crate::fdkinds::Special>, event: Option<u64>, others: &[u64]) -> Entry {
    if let Some(ev) = event {
        if !sp.take_event(ev, others) {
            sys::handle_close(ev);
        }
    }
    Entry::Special(sp)
}

/// One record: the description it holds at each of its numbers, or `Err` and the decoder closes its handles. Nothing is closed here: the handles are
/// the decoder's until this returns `Ok`.
fn take(
    e: fdbundle::Entry<'_>,
    later: &mut Vec<Later>,
    have_cwd: &mut bool,
    sink: &mut dyn Sink,
) -> Result<(), ()> {
    let nonblock = e.flags & bf::NONBLOCK != 0;
    let entry = match &e.body {
        Body::Pipe { way } => {
            let kind = match way {
                Way::Read => Kind::PipeRead,
                Way::Write => Kind::PipeWrite,
                Way::Duplex => Kind::Duplex,
            };
            let made = fd::stream(
                e.handles[0],
                e.flags & bf::PIPE_TTY != 0,
                kind,
                e.flags & bf::PIPE_PAIR != 0,
            );
            if let Entry::Stream(s) = &made {
                // (the event's bits are the flags when the record has one; the record's own are what they were when it was made)
                if !e.event.is_some_and(|ev| s.flags.take_event(ev, e.handles)) {
                    if let Some(ev) = e.event {
                        sys::handle_close(ev);
                    }
                    s.flags.set(NONBLOCK, nonblock);
                }
            }
            made
        }
        Body::File { off, path } => {
            let stream = e.handles.get(1).copied().unwrap_or(0);
            let file = fd::File::new(
                e.handles[0],
                // (a directory's path names a place in the namespace of the program that wrote it, and `openat` resolves names from it in this one: a record from another program
                // over a socket has none, so that a forged path gives its sender nothing of this program's authority. `openat` of a received directory is `EACCES`)
                path.filter(|_| sink.inherits()).map(pathres::parse_abs),
                *off,
                e.flags & bf::FILE_APPEND != 0,
                e.flags & bf::FILE_READ != 0,
                e.flags & bf::FILE_WRITE != 0,
                stream,
            )
            .with_directory(e.flags & bf::FILE_DIRECTORY != 0);
            Entry::File(Arc::new(file))
        }
        Body::Event => special(
            crate::fdkinds::from_event(
                e.handles[0],
                e.handles[1],
                e.flags & bf::EVENT_SEMAPHORE != 0,
                nonblock,
            )
            .map_err(|_| ())?,
            e.event,
            e.handles,
        ),
        Body::Timer { clock } => special(
            crate::fdkinds::from_timer(e.handles[0], *clock, nonblock),
            e.event,
            e.handles,
        ),
        Body::Signal { mask } => special(
            crate::fdkinds::from_signal(*mask, nonblock).map_err(|_| ())?,
            e.event,
            e.handles,
        ),
        Body::Pid { pid, koid } => {
            let (pid, koid) = if sink.inherits() {
                (*pid as c_int, *koid)
            } else {
                // (a record from another program over a socket: its pid and koid are not believed. The process is the one the handle names, its koid is the kernel's answer for the
                // handle, and no pid is kept, so that no signal or wait is routed to a process the sender chose by number. A handle that is not there, or names nothing, is refused)
                let h = e.handles.first().copied().unwrap_or(0);
                let k = if h == 0 { 0 } else { sys::koids(h).a1 as u64 };
                if k == 0 {
                    return Err(());
                }
                (0, k)
            };
            special(
                crate::fdkinds::from_pid(
                    e.handles.first().copied().unwrap_or(0),
                    pid,
                    koid,
                    nonblock,
                ),
                e.event,
                e.handles,
            )
        }
        Body::Memfd => Entry::File(Arc::new(fd::File::memfd(e.handles[0], e.handles[1]))),
        Body::Socket(k) => {
            let n = k.kind.handles();
            let sock = crate::socket::from_bundle(k, e.flags, &e.handles[..n]);
            sock.take_flags(e.event, e.handles, e.flags);
            Entry::Socket(sock)
        }
        Body::Unix {
            ty,
            role,
            local,
            peer,
            opts,
        } => {
            let ty = unixshim::Ty::of_socket_type(i32::from(*ty)).ok_or(())?;
            let local = unixshim::parse_sockaddr_un(local).map_err(|_| ())?;
            let peer = match peer {
                Some(p) => Some(unixshim::parse_sockaddr_un(p).map_err(|_| ())?),
                None => None,
            };
            Entry::Unix(
                crate::unix::from_record(
                    ty,
                    *role,
                    local,
                    peer,
                    e.handles,
                    e.event,
                    nonblock,
                    e.flags & bf::UNIX_SHUT_RD != 0,
                    e.flags & bf::UNIX_SHUT_WR != 0,
                    // (a peer named by another program over a socket is not taken: it says nothing this process can believe)
                    fdbundle::UnixOpts {
                        peer_pid: if sink.inherits() { opts.peer_pid } else { 0 },
                        ..*opts
                    },
                )
                .ok_or(())?,
            )
        }
        Body::Epoll => {
            // (a set cannot be rebuilt in a process with other numbers: none comes over a socket)
            if !sink.inherits() {
                return Err(());
            }
            Entry::Epoll(crate::poll::new_set().map_err(|_| ())?)
        }
        Body::Alias { of } => sink.find(*of).ok_or(())?,
        Body::EpollRegs { set, regs } => {
            if !sink.inherits() {
                return Err(());
            }
            let mut v = Vec::new();
            v.try_reserve_exact(regs.len()).map_err(|_| ())?;
            v.extend(regs.iter());
            later.try_reserve(1).map_err(|_| ())?;
            later.push(Later::Regs(*set, v));
            return Ok(());
        }
        // (what an `exec` keeps of the process itself: never from another program over a socket)
        Body::Kept {
            blocked,
            ignored,
            umask,
        } => {
            if !sink.inherits() {
                return Err(());
            }
            crate::sig::inherit(*blocked, *ignored);
            // (only an `exec` in place keeps these: the PID's children are asked of the server)
            crate::spawn::owe_children();
            fd::UMASK.store(*umask & 0o777, core::sync::atomic::Ordering::Relaxed);
            return Ok(());
        }
        Body::LockOwner {
            dev,
            ino,
            can,
            release,
        } => {
            if !sink.inherits() {
                return Err(());
            }
            fd::locks::inherit_owner(*dev, *ino, *can, *release, e.handles[0]);
            return Ok(());
        }
        Body::Listening { at } => {
            if !sink.inherits() {
                return Err(());
            }
            later.try_reserve(1).map_err(|_| ())?;
            later.push(Later::Listening(*at, e.handles[0]));
            return Ok(());
        }
        Body::LockToken => {
            if !sink.inherits() {
                return Err(());
            }
            fd::locks::inherit_token(e.handles[0]);
            return Ok(());
        }
        Body::TimerWall {
            at,
            generation,
            offset,
            ppb,
            period,
            cancel_on_set,
            cancelled,
            next,
        } => {
            // (from a starter alone, as the alarm)
            if !sink.inherits() {
                return Err(());
            }
            later.try_reserve(1).map_err(|_| ())?;
            later.push(Later::Wall(
                *at,
                crate::ptimer::Fd {
                    handle: 0,
                    under: clockmodel::page::Params {
                        generation: *generation,
                        offset: *offset,
                        ppb: *ppb,
                    },
                    period: *period,
                    cancel_on_set: *cancel_on_set,
                    cancelled: *cancelled,
                    next: Some(*next).filter(|&n| n != 0),
                    handed: false,
                },
            ));
            return Ok(());
        }
        Body::Alarm { value, period } => {
            // (from a starter alone: a peer that passes rights sets no timer here)
            if !sink.inherits() {
                return Err(());
            }
            later.try_reserve(1).map_err(|_| ())?;
            later.push(Later::Alarm(*value, *period));
            return Ok(());
        }
        Body::Cwd { path } => {
            if *have_cwd || !sink.inherits() {
                return Err(());
            }
            let mut p = Vec::new();
            p.try_reserve_exact(path.len()).map_err(|_| ())?;
            p.extend_from_slice(path);
            later.try_reserve(1).map_err(|_| ())?;
            later.push(Later::Cwd(p, e.handles[0]));
            *have_cwd = true;
            return Ok(());
        }
    };
    for n in e.numbers.iter() {
        sink.install(n, entry.clone());
    }
    Ok(())
}
