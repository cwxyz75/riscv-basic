//! `procd`: the `/proc` server (USER-VIEW-SPEC section 8, step UV6): a read-only, synthesized directory in front of the process server. It
//! holds a viewer's connection to `pidd` (SGN6, `proto::pid`) with the view of its session's scope, and the session's job; it can show nothing
//! else. So `/proc` lists the processes of the session's scope and of the scopes nested in it, and no other (UVI3), and the system files report
//! the session's job, not the machine.
//!
//! **A connection may be a process's** (`proto::file::op::TAG`, written by the launcher on the `/proc` connection a program is given, and by a
//! forked child on its own): `/proc` through it, and through its clones, shows what that process's scope sees, and `self` is it. A connection is
//! only tagged with a process it sees already, so a tag never widens a view. `cmdline` and `environ` are shown to any reader whose view holds
//! the process.
//!
//! ```text
//! /proc/<pid>/status   Name, State (R running, Z exited), Pid, ExitCode
//! /proc/<pid>/stat     `pid (name) R|Z`
//! /proc/<pid>/cmdline  the arguments, each ended by a NUL
//! /proc/<pid>/environ  the environment it was started with, each string ended by a NUL
//! /proc/self           the tagged process's directory
//! /proc/meminfo        MemTotal, MemFree, MemAvailable in kB: the session job's pages (a compat rendering of `object_get_info`'s JOB topic); CommitLimit and Committed_AS (the
//!                       job's page limit and what it has committed: `object_get_info`'s JOB topic), Cached (the cache of the session's pagers, from `memd`'s scope for the
//!                       session: T322) and SwapTotal and SwapFree (none until `swapd`). Never more than the session's own job (UVI3).
//! /proc/cpuinfo        one `processor : N` stanza per online hart
//! /proc/uptime         seconds since boot, and an idle time of 0.00
//! /proc/loadavg        `0.00 0.00 0.00 <running>/<known> <last pid>`: the averages are not measured (work item T131)
//! /proc/threads        the live threads of the session's job and every job below it, one decimal number (`object_get_info`'s JOB topic: AVR5's test of the shell: sixteen
//!                       programs whose requests wait for their pagers cost the shell no thread)
//! ```
//!
//! **A file is rendered once, at its open (STR12, OD394).** `OPEN` (and `CLONE`) of a file renders its text, writes it into a VMO of its own with the text's
//! length as its content size, and replies with a **File** of it (READ, INSPECT, TRANSFER; STR17): the client makes its read-only stream from it, in its own job, and reads,
//! seeks and asks the size through the stream, so a file read in pieces is one moment's rendering, and `READ` and `GETSIZE` are not messages this server answers. The VMO and its File are
//! this server's, per open by nature (a rendering is made for each open), and are charged to the opener's account (`held_bytes`, rounded up to the pages the VMO takes, and the File's
//! object) and go, and the charge with it, when the kernel says nothing outside holds it (`NO_HOLDERS`). `FSTAT` says the size of the
//! rendering the connection was opened on; `STAT` by path says 0 and renders nothing, as Linux's `/proc` does.
//!
//! Handles: `ServiceFs` (the root connection), `Job` (the session job, INSPECT), `ServicePid` (the viewer's connection to `pidd`), `ServiceMemd`
//! (optional: a connection to `memd`'s scope for this session).
#![no_std]
#![no_main]

use falloc::{FMap, FVec, OrAbort, Reserved};
use proto::file::{self, flags, op, rights as pr, status};
use proto::startup::Role;
use rt::abi::signals;
use rt::pid::Info;
use rt::pipeline::{Backend, Event};
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits};

const POOL: Limits = Limits::NONE;
/// The port key of the channel to `memd` (a back end of the loop).
const MEMD_KEY: u64 = 1 << 63 | 1;
const PAGE_KB: u64 = 4;
/// Port keys of the snapshots' VMOs, bound for NO_HOLDERS: the tag with the snapshot's number in the low bits (the top bit set, as every key that is no connection's, and bit 61: `MEMD_KEY` has none of these together).
const SNAP_KEY: u64 = 1 << 63 | 1 << 61;
const PAGE: usize = 4096;
/// What the File of a rendering is charged to the opener's account beside the VMO's pages (`held_bytes`, STR17): the one more object of this server's job that an open makes.
const FILE_OBJECT_BYTES: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PidFile {
    Status,
    Stat,
    Cmdline,
    Environ,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SysFile {
    Meminfo,
    Cpuinfo,
    Uptime,
    Loadavg,
    Threads,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Node {
    Root,
    Pid(u32),
    PidFile(u32, PidFile),
    Sys(SysFile),
}

impl Node {
    fn is_dir(self) -> bool {
        matches!(self, Node::Root | Node::Pid(_))
    }
}

const PID_FILES: [(&[u8], PidFile); 4] = [
    (b"status", PidFile::Status),
    (b"stat", PidFile::Stat),
    (b"cmdline", PidFile::Cmdline),
    (b"environ", PidFile::Environ),
];
/// (`proto::procfs::SYS_NAMES` lists the same names in the same order, for the page of the root directory.)
const SYS_FILES: [(&[u8], SysFile); 5] = [
    (proto::procfs::SYS_NAMES[0], SysFile::Meminfo),
    (proto::procfs::SYS_NAMES[1], SysFile::Cpuinfo),
    (proto::procfs::SYS_NAMES[2], SysFile::Uptime),
    (proto::procfs::SYS_NAMES[3], SysFile::Loadavg),
    (proto::procfs::SYS_NAMES[4], SysFile::Threads),
];

struct Conn {
    node: Node,
    rights: u32,
    /// The connection's port key (set once the runtime has given it): a waiter for `memd`'s figures is found, and dropped, by it.
    key: u64,
    /// The length of the rendering this file connection was opened on (what `FSTAT` says); 0 for a directory.
    size: u64,
    /// The number of the rendering it was opened on (0: none); when the connection closes the rendering is noted for a refusal to look at.
    snap: u64,
    /// The process the connection is tagged as (0: none), and the scope it sees (0: the server's viewer's, the session's).
    me: u32,
    scope: u64,
}

/// What a rendering is kept in for the client that opened it: the server's handle to the VMO (the maker's), and what the opener's account was charged for it.
struct Snap {
    vmo: u64,
    charged: u32,
    account: AccountId,
}

struct Procd {
    core: Core<Conn>,
    job: Option<u64>,
    /// A connection to `memd` (the session's scope), asked for the cache and swap lines of `meminfo`: a pipelined call (OD280
    /// D7), so the other requests are served while it is out.
    memd: Option<Backend<()>>,
    /// `memd`'s figures while the requests that waited for them are being answered (`None` outside that, or no `memd`).
    memd_figures: Option<proto::memd::Stat>,
    /// Who waits for `memd`'s figures: the connection and its request, handled again when they come. One request to `memd` is
    /// outstanding for all of them.
    memd_waiters: FMap<u64, (Req, FVec<u8>, Option<u64>)>,
    /// The renderings some stream outside still holds, by number (the low bits of the port key that reports their last holder going).
    snaps: FMap<u64, Snap>,
    /// The renderings whose connection has closed (what a refusal for `held_bytes` looks at).
    closing: svc::Closing,
    next_snap: u64,
    /// The viewer's connection to `pidd`.
    pidd: u64,
}

/// A connection's view: the process it is tagged as, and the scope it sees.
type View = (u32, u64);

/// The strings of a block (each a `u32` length and its bytes); a block cut short ends the list.
fn block_strings(mut b: &[u8]) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        let (n, rest) = b.split_first_chunk::<4>()?;
        let n = u32::from_le_bytes(*n) as usize;
        let s = rest.get(..n)?;
        b = &rest[n..];
        Some(s)
    })
}

/// The PIDs a view sees, a page of `pidd`'s at a time.
struct Pids<'a> {
    pidd: u64,
    scope: u64,
    after: u32,
    buf: [u32; proto::pid::PAGE_PIDS],
    at: usize,
    len: usize,
    done: bool,
    failed: &'a core::cell::Cell<bool>,
}

impl Iterator for Pids<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        while self.at == self.len {
            if self.done {
                return None;
            }
            match rt::pid::page(self.pidd, self.scope, self.after, &mut self.buf) {
                Ok((n, next)) => {
                    (self.at, self.len) = (0, n);
                    self.after = next;
                    self.done = next == 0;
                }
                Err(e) => {
                    self.failed.set(e != proto::pid::status::NO_PROCESS);
                    return None;
                }
            }
        }
        self.at += 1;
        Some(self.buf[self.at - 1])
    }
}

fn parse_pid(name: &[u8]) -> Option<u32> {
    if name.is_empty() || name.len() > 9 || (name.len() > 1 && name[0] == b'0') {
        return None;
    }
    let mut n = 0u32;
    for &b in name {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + u32::from(b - b'0');
    }
    Some(n)
}

impl Procd {
    /// Is `msg`, from connection `key`, a request whose answer holds `meminfo`'s figures (the open that renders it)?
    fn reads_meminfo(&self, key: u64, msg: &[u8]) -> bool {
        let (Ok(req), Some(c)) = (file::decode_request(msg), self.core.conn(key)) else {
            return false;
        };
        let target = match req.op {
            // (only a path that can name it is walked twice)
            op::OPEN if req.payload.ends_with(b"meminfo") => {
                self.resolve((c.me, c.scope), c.node, req.payload)
            }
            op::CLONE => Some(c.node),
            _ => None,
        };
        matches!(target, Some(Node::Sys(SysFile::Meminfo)))
    }

    /// Have `memd`'s figures on their way. `false`: there is no `memd` to ask. A `memd` that is alive answers; one that dies
    /// ends the wait (no deadline).
    fn ask_memd(&mut self) -> bool {
        let Some(m) = self.memd.as_mut() else {
            return false;
        };
        m.outstanding() > 0
            || m.submit((), |txid| {
                proto::memd::encode_request(txid, proto::memd::OP_STAT, &[])
            })
            .is_ok()
    }

    /// `memd` answered, or died: handle the requests that waited.
    fn memd_answered(&mut self, e: Event<()>) {
        self.memd_figures = match e {
            Event::Reply { bytes, handles, .. } => {
                for &h in handles.iter() {
                    sys::handle_close(h);
                }
                proto::memd::decode_reply(&bytes)
                    .filter(|r| r.status == proto::memd::status::OK)
                    .and_then(|r| proto::memd::Stat::decode(r.payload))
            }
            Event::Unavailable { .. } => None,
        };
        let mut waiting = core::mem::take(&mut self.memd_waiters);
        while let Some(key) = waiting.first_key_value().map(|(k, _)| *k) {
            let Some((rq, msg, ep)) = waiting.remove(&key) else {
                break;
            };
            // (the client may have gone meanwhile)
            if self.core.has_conn(key) {
                self.answer(rq, &msg, ep);
                self.core.resume(key);
            } else if let Some(h) = ep {
                sys::handle_close(h);
            }
        }
        self.memd_figures = None;
    }

    /// Write the name to show: the process's display name when it has one (OF6), else the first argument. **To print only (NM1)**: no entry is
    /// found, matched or ordered by it (processes are found by PID), and the shown name is whatever the program or its launcher set. Written
    /// as it is read (invalid UTF-8 as U+FFFD), allocating only through `out`.
    fn write_name(proc: u64, first: &[u8], out: &mut Out) -> core::fmt::Result {
        if proc != 0 {
            if let Ok(n) = rt::name::get(proc) {
                if !n.as_bytes().is_empty() {
                    return Self::write_lossy(n.as_bytes(), out);
                }
            }
        }
        Self::write_lossy(first, out)
    }

    fn write_lossy(bytes: &[u8], out: &mut Out) -> core::fmt::Result {
        use core::fmt::Write;
        for chunk in bytes.utf8_chunks() {
            out.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                out.write_str("\u{FFFD}")?;
            }
        }
        Ok(())
    }

    /// Whether the view sees `pid`: a failure of `pidd` to say (no memory) reads as not there.
    fn sees(&self, scope: u64, pid: u32) -> bool {
        rt::pid::scope_of(self.pidd, scope, pid).is_ok()
    }

    fn child(&self, (me, scope): View, node: Node, name: &[u8]) -> Option<Node> {
        match node {
            Node::Root => {
                let pid = match name {
                    b"self" => (me != 0).then_some(me),
                    _ => parse_pid(name),
                };
                if let Some(pid) = pid {
                    return self.sees(scope, pid).then_some(Node::Pid(pid));
                }
                SYS_FILES
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, f)| Node::Sys(*f))
            }
            Node::Pid(p) => PID_FILES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, f)| Node::PidFile(p, *f)),
            _ => None,
        }
    }

    /// Resolve a relative path (components separated by `/`) from `node`.
    fn resolve(&self, view: View, node: Node, path: &[u8]) -> Option<Node> {
        let mut cur = node;
        for comp in path.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            cur = self.child(view, cur, comp)?;
        }
        Some(cur)
    }

    /// The view of connection `key`.
    fn view(&self, key: u64) -> View {
        self.core.conn(key).map_or((0, 0), |c| (c.me, c.scope))
    }

    /// The strings' block of a process: `None` when the heap cannot hold it.
    fn strings(i: &Info) -> Option<FVec<u8>> {
        let mut block = FVec::new();
        if i.strings != 0 && i.len != 0 {
            block.try_resize(i.len as usize, 0).ok()?;
            if sys::vmo_read_all(i.strings, 0, &mut block) != 0 {
                block.clear();
            }
        }
        Some(block)
    }

    /// The first string of a process's block, which is its name: read by itself, not with the arguments after it.
    fn first_string(i: &Info) -> Option<FVec<u8>> {
        let mut first = FVec::new();
        let mut n = [0u8; 4];
        if i.strings != 0 && i.argc > 0 && sys::vmo_read_all(i.strings, 0, &mut n) == 0 {
            let n = u32::from_le_bytes(n).min(i.len.saturating_sub(4));
            first.try_resize(n as usize, 0).ok()?;
            if sys::vmo_read_all(i.strings, 4, &mut first) != 0 {
                first.clear();
            }
        }
        Some(first)
    }

    /// `cmdline` (`env` false) or `environ`: each string of the block with a NUL after it.
    fn write_strings(block: &[u8], skip: u32, take: u32, out: &mut Out) -> core::fmt::Result {
        for s in block_strings(block).skip(skip as usize).take(take as usize) {
            out.v
                .try_extend_from_slice(s)
                .and_then(|()| out.v.try_push(0))
                .map_err(|_| core::fmt::Error)?;
        }
        Ok(())
    }

    /// The files of one process; `Err` for a shortage of memory, here or in `pidd`. A process that has gone renders empty.
    fn render_pid(&self, scope: u64, pid: u32, f: PidFile, out: &mut Out) -> core::fmt::Result {
        use core::fmt::Write;
        let i = match rt::pid::info(self.pidd, scope, pid) {
            Ok(i) => i,
            Err(proto::pid::status::NO_PROCESS) => return Ok(()),
            Err(_) => return Err(core::fmt::Error),
        };
        let exited = i.state == proto::pid::state::EXITED;
        let state = if exited { "Z" } else { "R" };
        let whole = matches!(f, PidFile::Cmdline | PidFile::Environ);
        let block = if whole {
            Self::strings(&i)
        } else {
            Self::first_string(&i)
        }
        .ok_or(core::fmt::Error)?;
        let first: &[u8] = if whole { b"" } else { &block };
        match f {
            PidFile::Status => {
                out.write_str("Name:\t")?;
                Self::write_name(i.proc, first, out)?;
                write!(out, "\nState:\t{state}\nPid:\t{pid}\nPPid:\t{}\n", i.ppid)?;
                if exited {
                    writeln!(out, "ExitCode:\t{}", i.code)?;
                }
            }
            PidFile::Stat => {
                write!(out, "{pid} (")?;
                Self::write_name(i.proc, first, out)?;
                writeln!(out, ") {state}")?;
            }
            PidFile::Cmdline => Self::write_strings(&block, 0, i.argc, out)?,
            PidFile::Environ => Self::write_strings(&block, i.argc, i.envc, out)?,
        }
        Ok(())
    }

    /// The text of a file, built in a buffer that is grown with a fallible call and never aborts: `None` when the heap cannot hold it (the caller
    /// answers NO_MEMORY, and the connection lives).
    fn render(&self, scope: u64, node: Node) -> Option<FVec<u8>> {
        use core::fmt::Write;
        let mut out = Out {
            v: FVec::new(),
            ok: true,
        };
        let done = (|| -> core::fmt::Result {
            match node {
                Node::PidFile(pid, f) => self.render_pid(scope, pid, f, &mut out)?,
                Node::Sys(SysFile::Meminfo) => {
                    // (QDEF1, KLIM9: the limit in force along the session job's chain, the machine's commit limit when none has one, and the room under it)
                    let (total, free, committed) = match self.job {
                        Some(j) => {
                            let used = sys::job_usage(j, sys::Reading::Pages);
                            let force = sys::job_usage(j, sys::Reading::PagesInForce);
                            if used.status == 0 && force.status == 0 {
                                let (limit, room) = (force.a1 as u64, force.a2 as u64);
                                (
                                    limit.saturating_mul(PAGE_KB),
                                    room.saturating_mul(PAGE_KB),
                                    (used.a1 as u64).saturating_mul(PAGE_KB),
                                )
                            } else {
                                (0, 0, 0)
                            }
                        }
                        None => (0, 0, 0),
                    };
                    // the cache and swap lines: the session's pagers' pages and the swap, from memd (none held, none: 0)
                    let (cached, swap_total, swap_free) = match self.memd_figures {
                        Some(st) => (
                            st.cache_pages.saturating_mul(PAGE_KB),
                            st.swap_total.saturating_mul(PAGE_KB),
                            st.swap_free.saturating_mul(PAGE_KB),
                        ),
                        None => (0, 0, 0),
                    };
                    write!(
                        out,
                        "MemTotal:       {total} kB\nMemFree:        {free} kB\nMemAvailable:   {free} kB\nCommitLimit:    {total} kB\nCommitted_AS:   {committed} kB\nCached:         {cached} kB\nSwapTotal:      {swap_total} kB\nSwapFree:       {swap_free} kB\n"
                    )?;
                }
                Node::Sys(SysFile::Cpuinfo) => {
                    let n = self.job.map_or(1, |j| {
                        let r = sys::job_usage(j, sys::Reading::Processors);
                        if r.status == 0 {
                            (r.a1 as u64).max(1)
                        } else {
                            1
                        }
                    });
                    for i in 0..n {
                        write!(out, "processor\t: {i}\n\n")?;
                    }
                }
                Node::Sys(SysFile::Uptime) => {
                    let ms = sys::clock_get();
                    writeln!(out, "{}.{:02} 0.00", ms / 1000, (ms % 1000) / 10)?;
                }
                Node::Sys(SysFile::Threads) => {
                    let n = self.job.map_or(0, |j| {
                        let r = sys::job_usage(j, sys::Reading::Threads);
                        if r.status == 0 {
                            r.a1 as u64
                        } else {
                            0
                        }
                    });
                    writeln!(out, "{n}")?;
                }
                Node::Sys(SysFile::Loadavg) => {
                    let (running, known, last) =
                        rt::pid::summary(self.pidd, scope).map_err(|_| core::fmt::Error)?;
                    writeln!(out, "0.00 0.00 0.00 {running}/{known} {last}")?;
                }
                _ => {}
            }
            Ok(())
        })();
        (done.is_ok() && out.ok).then_some(out.v)
    }

    /// One page of a directory after `cookie`, encoded (`file::encode_entries`) entry by entry with no vector of entries: the root reads one page of
    /// the pids (`proto::procfs`), not every pid. `None` when the heap cannot hold it.
    fn listing(
        &self,
        scope: u64,
        node: Node,
        cookie: &[u8],
        page_bytes: usize,
    ) -> Option<(falloc::FVec<u8>, usize)> {
        match node {
            // (the shortest entry is a one-byte name and its 3 bytes of framing)
            Node::Root => {
                let failed = core::cell::Cell::new(false);
                let page = proto::procfs::try_root_listing(
                    |from| Pids {
                        pidd: self.pidd,
                        scope,
                        after: match from {
                            core::ops::Bound::Excluded(p) => p,
                            _ => 0,
                        },
                        buf: [0; proto::pid::PAGE_PIDS],
                        at: 0,
                        len: 0,
                        done: false,
                        failed: &failed,
                    },
                    cookie,
                    page_bytes,
                )
                .ok();
                page.filter(|_| !failed.get())
            }
            Node::Pid(_) => {
                let names: [&[u8]; 4] = [
                    PID_FILES[0].0,
                    PID_FILES[1].0,
                    PID_FILES[2].0,
                    PID_FILES[3].0,
                ];
                let mut out = falloc::FVec::new();
                let mut n = 0;
                if let Some(from) = proto::procfs::static_from(&names, cookie) {
                    for name in &names[from..] {
                        match file::push_entry(&mut out, page_bytes, false, false, 0, name) {
                            Err(_) => return None,
                            Ok(false) => break,
                            Ok(true) => n += 1,
                        }
                    }
                }
                Some((out, n))
            }
            _ => Some((falloc::FVec::new(), 0)),
        }
    }

    /// The heap cannot hold the answer: a header with NO_MEMORY, and the connection lives.
    fn no_memory(&mut self, rq: Req, txid: u32) {
        self.send(rq, txid, rt::abi::status::Status::NoMemory.code(), 0, &[]);
    }

    fn send(&mut self, rq: Req, txid: u32, st: i32, a: u64, payload: &[u8]) {
        self.send_with(rq, txid, st, a, payload, None)
    }

    /// `send`, with a handle for the client (a File): closed here if the reply cannot be made.
    fn send_with(
        &mut self,
        rq: Req,
        txid: u32,
        st: i32,
        a: u64,
        payload: &[u8],
        handle: Option<u64>,
    ) {
        // (a header alone is built on the stack: what was done is what is answered, memory or none)
        if payload.is_empty() {
            let header = file::reply_header(txid, st, a);
            if self.core.reply_copy(rq, &header, handle) == Sent::Closed {
                while let Some(c) = self.core.pop_closed() {
                    self.closed(c);
                }
            }
            return;
        }
        match (file::Reply {
            txid,
            status: st,
            a,
            payload,
        })
        .encode()
        {
            Ok(b) => {
                if self.core.reply(rq, b, handle) == Sent::Closed {
                    while let Some(c) = self.core.pop_closed() {
                        self.closed(c);
                    }
                }
            }
            // (out of memory for a reply: a short NO_MEMORY, a header alone, and the connection lives)
            Err(file::FrameError::NoMemory) => {
                close_handle(handle);
                self.send(rq, txid, rt::abi::status::Status::NoMemory.code(), 0, &[])
            }
            Err(_) => {
                close_handle(handle);
                self.core.close_conn(rq.key)
            }
        }
    }

    /// The last holder of snapshot `id`'s VMO has gone: the server's handle goes, and the charge to the opener's account returns.
    fn snapshot_released(&mut self, id: u64) {
        let Some(s) = self.snaps.remove(&id) else {
            return;
        };
        self.closing.forget(id);
        sys::handle_close(s.vmo);
        self.core.release_held(s.account, s.charged);
    }

    /// A charge is refused for the account's `held_bytes`: the renderings whose connection has closed and whose last holder has gone, but whose report has not been taken yet
    /// (the memory worker settles it a little after the close), are given back first, as `Core::admit` ends the closed connections of a full account before it refuses. The
    /// list is of the closed connections' renderings only (`svc::Closing`): each is looked at once per refusal by the count the kernel keeps (`outside`), and no live
    /// rendering is looked at, however many there are.
    fn release_unheld(&mut self) {
        // (the connections ended in this batch of events are handed over at its end: take them now, so that the renderings of a client that closed one and asked for another are noted)
        while let Some(c) = self.core.pop_closed() {
            self.closed(c);
        }
        let snaps = &self.snaps;
        let ids = self.closing.take_unheld(|id| {
            snaps.get(&id).is_some_and(|s| {
                let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
                sys::object_get_info(s.vmo, rt::abi::info::VMO, &mut buf).status == 0
                    && rt::abi::info::VmoInfo::from_bytes(&buf).outside == 0
            })
        });
        for &id in ids.iter() {
            self.snapshot_released(id);
        }
    }

    /// The rendering of `target`, made once for a connection `account` opens: written into a VMO, charged to `account`, and given as a File of it with READ, INSPECT and TRANSFER, from which the
    /// client makes its read-only stream in its own job (STR17). The File is made at open, so it is counted from its making: the level of NO_HOLDERS is down before the reply, and a reader can never
    /// meet a freed rendering. The length, the File and the rendering's id. A shortage (heap, the account's `held_bytes`, the machine) is a plain failure with nothing left behind.
    fn snapshot(
        &mut self,
        scope: u64,
        target: Node,
        account: AccountId,
    ) -> Result<(u64, u64, u64), i32> {
        let nomem = rt::abi::status::Status::NoMemory.code();
        let Some(text) = self.render(scope, target) else {
            return Err(nomem);
        };
        let len = text.len();
        // (a VMO has at least a page, and the account pays for the pages the file takes and for the File that lends them: the one object of this server's job besides the VMO's)
        let bytes = len.div_ceil(PAGE).max(1) * PAGE + FILE_OBJECT_BYTES;
        let charged = u32::try_from(bytes).map_err(|_| nomem)?;
        self.snaps.reserve(1).map_err(|_| nomem)?;
        let mut charge = self.core.accounts().charge_held(account, charged);
        if matches!(charge, Err(svc::Refuse::Quota)) {
            self.release_unheld();
            charge = self.core.accounts().charge_held(account, charged);
        }
        match charge {
            Ok(()) => {}
            Err(svc::Refuse::Quota) => return Err(status::QUOTA),
            Err(svc::Refuse::NoMemory) => return Err(nomem),
            Err(_) => return Err(status::BAD_REQUEST),
        }
        match self.make_snapshot(&text) {
            Ok((vmo, stream)) => {
                let id = self.next_snap;
                self.next_snap += 1;
                // (room was made above: this cannot refuse)
                self.snaps
                    .insert_reserved(
                        id,
                        Snap {
                            vmo,
                            charged,
                            account,
                        },
                    )
                    .reserved();
                // (bound last: the level of NO_HOLDERS is down while the File lives, from its making, and the report comes once, when its last holder leaves)
                let b = sys::port_bind_flags(
                    self.core.port(),
                    vmo,
                    signals::NO_HOLDERS,
                    SNAP_KEY | id,
                    rt::abi::port_flags::ONESHOT,
                );
                if b.status != 0 {
                    self.snaps.remove(&id);
                    sys::handle_close(stream);
                    sys::handle_close(vmo);
                    self.core.release_held(account, charged);
                    return Err(b.status);
                }
                Ok((len as u64, stream, id))
            }
            Err(st) => {
                self.core.release_held(account, charged);
                Err(st)
            }
        }
    }

    /// A VMO holding `text` with its length as the content size, and a File of it that reads: the VMO's maker handle and the File (READ, INSPECT, TRANSFER). The VMO is made at the text's own
    /// length (STR18: its content size is that length from its creation, and the pages after the text's last byte are zeros), so nothing sets a size; an empty rendering is one page of its
    /// own, whose content size is cut to 0.
    fn make_snapshot(&mut self, text: &[u8]) -> Result<(u64, u64), i32> {
        use rt::abi::rights::Rights;
        let made =
            sys::vmo_create_bytes(if text.is_empty() { PAGE } else { text.len() } as u64, 0, 0);
        if made.status != 0 {
            return Err(made.status);
        }
        let vmo = made.a1 as u64;
        let fail = |st: i32| {
            sys::handle_close(vmo);
            Err(st)
        };
        if text.is_empty() {
            let c = sys::vmo_set_content_size(vmo, 0);
            if c.status != 0 {
                return fail(c.status);
            }
        } else {
            let w = sys::vmo_write(vmo, 0, text.as_ptr(), text.len());
            if w.status != 0 {
                return fail(w.status);
            }
        }
        // (STR15: a size claims nothing: the snapshot is claimed by an object of its own, which has WAIT, and the level NO_HOLDERS is on its handle; it takes the plain handle's place)
        let m = sys::vmo_create_maker(vmo, 0);
        if m.status != 0 {
            return fail(m.status);
        }
        sys::handle_close(vmo);
        let vmo = m.a1 as u64;
        let fail = |st: i32| {
            sys::handle_close(vmo);
            Err(st)
        };
        let file = sys::file_create(
            vmo,
            u64::from(Rights::READ.0 | Rights::INSPECT.0 | Rights::TRANSFER.0),
            0,
        );
        if file.status != 0 {
            return fail(file.status);
        }
        Ok((vmo, file.a1 as u64))
    }
}

impl Service for Procd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn other_event(&mut self, key: u64, observed: u32) {
        if key & (7 << 61) == SNAP_KEY && observed & signals::NO_HOLDERS != 0 {
            self.snapshot_released(key & !SNAP_KEY);
        }
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        let key = rq.key;
        // (an open carries the new connection's end: one that carries more than one handle is refused by `answer`)
        if handles.len() <= 1 && self.reads_meminfo(key, msg) {
            // (the copy of the request and its place in the map are taken before the request is parked; a heap without them answers it now,
            // as it does when memd is not there)
            let copy = service::try_copy(msg).filter(|_| self.memd_waiters.reserve(1).is_ok());
            if let Some(copy) = copy {
                if self.ask_memd() {
                    self.core.park(key);
                    // (one entry per parked connection, and `closed` drops the entry of one that leaves while it waits, and closes the end it carried)
                    self.memd_waiters
                        .insert_reserved(key, (rq, copy, handles.first().copied()))
                        .map(drop)
                        .reserved();
                    return;
                }
            }
        }
        self.answer(rq, msg, handles.first().copied());
    }

    fn backend(&mut self, _key: u64) {
        while let Some(e) = self.memd.as_mut().and_then(|m| m.next()) {
            self.memd_answered(e);
        }
        if let Some(m) = self.memd.take_if(|m| m.is_dead()) {
            self.core.unwatch_backend(MEMD_KEY);
            sys::handle_close(m.channel());
        }
    }

    fn closed(&mut self, conn: Conn) {
        if conn.snap != 0 {
            self.closing.note(conn.snap);
        }
        if let Some((_, _, Some(ep))) = self.memd_waiters.remove(&conn.key) {
            sys::handle_close(ep);
        }
    }
}

fn close_handle(h: Option<u64>) {
    if let Some(h) = h {
        sys::handle_close(h);
    }
}

impl Procd {
    /// `TAG`: the connection is `pid`'s, if it sees it already.
    fn tag(&mut self, key: u64, pid: u64) -> i32 {
        let (_, from) = self.view(key);
        let Ok(pid) = u32::try_from(pid) else {
            return status::NOT_FOUND;
        };
        match rt::pid::scope_of(self.pidd, from, pid) {
            Ok(scope) => {
                if let Some(c) = self.core.conn_mut(key) {
                    (c.me, c.scope) = (pid, scope);
                }
                0
            }
            Err(_) => status::NOT_FOUND,
        }
    }

    /// Answer one request.
    fn answer(&mut self, rq: Req, msg: &[u8], ep: Option<u64>) {
        let key = rq.key;
        let close_ep = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        let Ok(req) = file::decode_request(msg) else {
            close_ep(ep);
            match file::peek_txid(msg) {
                Some(t) => self.send(rq, t, status::BAD_REQUEST, 0, &[]),
                None => self.core.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        if op::handles(req.op) != Some(usize::from(ep.is_some())) {
            close_ep(ep);
            return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
        }
        let (node, rights) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (c.node, c.rights)
        };
        // (written, not called, by whoever gives the connection to a process: see the module's text)
        if req.op == op::TAG {
            let st = self.tag(key, req.a);
            if rq.rid != 0 {
                self.send(rq, txid, st, 0, &[]);
            }
            // (a tag that did not take leaves the connection with its starter's view, which is not the program's to have)
            if st != 0 {
                self.core.close_conn(key);
            }
            return;
        }
        let is_dir = node.is_dir();
        let denied = rt::abi::status::Status::AccessDenied.code();
        let need = |r: u32| rights & r == r;
        if req.op != op::CLONE && req.op != op::ACCOUNT && op::is_directory_op(req.op) != is_dir {
            close_ep(ep);
            let st = if is_dir {
                status::IS_DIRECTORY
            } else {
                status::NOT_DIRECTORY
            };
            return self.send(rq, txid, st, 0, &[]);
        }
        match req.op {
            op::OPEN | op::CLONE => {
                let path: &[u8] = if req.op == op::OPEN { req.payload } else { &[] };
                let Some(ep) = ep else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                };
                if (req.op == op::OPEN && !need(pr::READ)) || req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                // a read-only tree: nothing is created or truncated, and no connection may write
                if req.flags & (flags::CREATE | flags::TRUNCATE) != 0 || req.rights & pr::WRITE != 0
                {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                if !path.is_empty() && file::split_path(path).is_err() {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                }
                let (me, scope) = self.view(key);
                let Some(target) = self.resolve((me, scope), node, path) else {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::NOT_FOUND, 0, &[]);
                };
                if req.flags & flags::DIRECTORY != 0 && !target.is_dir() {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::NOT_DIRECTORY, 0, &[]);
                }
                if target.is_dir() && req.flags & flags::DIRECTORY == 0 && !path.is_empty() {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::IS_DIRECTORY, 0, &[]);
                }
                let account = self
                    .core
                    .account_of(key)
                    .expect("a live connection has an account");
                let refused = |e: svc::Refuse| match e {
                    svc::Refuse::NoMemory => rt::abi::status::Status::NoMemory.code(),
                    svc::Refuse::Quota => status::QUOTA,
                    _ => status::BAD_REQUEST,
                };
                // (the connection limit first: nothing is rendered for an open that will be refused)
                if let Err(e) = self.core.admit(account) {
                    sys::handle_close(ep);
                    return self.send(rq, txid, refused(e), 0, &[]);
                }
                // a file is rendered now, once, for the connection (a directory, and a connection that may not read, have no text)
                let (size, stream, snap) = if !target.is_dir() && req.rights & pr::READ != 0 {
                    match self.snapshot(scope, target, account) {
                        Ok((size, stream, snap)) => (size, Some(stream), snap),
                        Err(st) => {
                            sys::handle_close(ep);
                            return self.send(rq, txid, st, 0, &[]);
                        }
                    }
                } else {
                    (0, None, 0)
                };
                match self.core.try_add_conn(
                    ep,
                    account,
                    Conn {
                        node: target,
                        rights: req.rights,
                        key: 0,
                        size,
                        snap,
                        me,
                        scope,
                    },
                ) {
                    Ok(k) => {
                        if let Some(c) = self.core.conn_mut(k) {
                            c.key = k;
                        }
                    }
                    Err(e) => {
                        // (the File goes with the reply that is not sent: its last holder leaving frees the rendering)
                        close_handle(stream);
                        sys::handle_close(ep);
                        return self.send(rq, txid, refused(e), 0, &[]);
                    }
                }
                self.send_with(
                    rq,
                    txid,
                    0,
                    if target.is_dir() { 2 } else { 1 },
                    &[],
                    stream,
                );
            }
            op::ACCOUNT => {
                // The root of a new account (R-SPEC section 3), on a directory: `a` is the connection limit (low 32 bits) and the in-flight limit (high 32), `b` the bytes
                // held for the account's clients (`held_bytes`: what the renderings it opened are charged to), the payload the file-bytes limit (kept for the chain's checks:
                // no file data is held here). Its rights may not exceed this connection's.
                let Some(ep) = ep else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                };
                if !is_dir {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::NOT_DIRECTORY, 0, &[]);
                }
                let new_rights = match fileserver::account_rights(req.flags, req.rights, rights) {
                    Ok(r) => r,
                    Err(st) => {
                        sys::handle_close(ep);
                        return self.send(rq, txid, st, 0, &[]);
                    }
                };
                let (Ok(held_bytes), Some(file_bytes)) = (
                    u32::try_from(req.b),
                    file::account_file_bytes(req.payload).and_then(Limits::file_bytes_from_wire),
                ) else {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                };
                let limits = Limits {
                    conns: req.a as u32,
                    held_bytes,
                    inflight: (req.a >> 32) as u32,
                    stream_bytes: u64::MAX,
                    file_bytes,
                };
                let parent = self
                    .core
                    .account_of(key)
                    .expect("a live connection has an account");
                let st = |e: svc::Refuse| match e {
                    svc::Refuse::NoMemory => rt::abi::status::Status::NoMemory.code(),
                    svc::Refuse::Quota => status::QUOTA,
                    // looser than the connection's own account allows
                    _ => status::BAD_REQUEST,
                };
                let account = match self.core.open_account(parent, limits) {
                    Ok(a) => a,
                    Err(e) => {
                        sys::handle_close(ep);
                        return self.send(rq, txid, st(e), 0, &[]);
                    }
                };
                match self.core.try_add_conn(ep, account, {
                    let (me, scope) = self.view(key);
                    Conn {
                        node,
                        rights: new_rights,
                        key: 0,
                        size: 0,
                        snap: 0,
                        me,
                        scope,
                    }
                }) {
                    Ok(k) => {
                        if let Some(c) = self.core.conn_mut(k) {
                            c.key = k;
                        }
                        self.send(rq, txid, 0, 2, &[]);
                    }
                    Err(e) => {
                        // (an account with no connection is no account)
                        self.core.reap_account(account);
                        sys::handle_close(ep);
                        self.send(rq, txid, st(e), 0, &[]);
                    }
                }
            }
            op::READDIR => {
                if !need(pr::ENUMERATE) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let page = file::dir_page(req.b);
                match self.listing(self.view(key).1, node, req.payload, page) {
                    Some((bytes, n)) => self.send(rq, txid, 0, n as u64, &bytes),
                    None => self.no_memory(rq, txid),
                }
            }
            op::STAT | op::FSTAT => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let target = if req.op == op::FSTAT || req.payload.is_empty() {
                    Some(node)
                } else {
                    self.resolve(self.view(key), node, req.payload)
                };
                let Some(t) = target else {
                    return self.send(rq, txid, status::NOT_FOUND, 0, &[]);
                };
                // (a file's size is the rendering its connection was opened on, and a stat by path renders nothing and says 0, as Linux's `/proc` does)
                let size = if req.op == op::FSTAT && !t.is_dir() {
                    self.core.conn(key).map_or(0, |c| c.size)
                } else {
                    0
                };
                let info = file::StatInfo {
                    kind: if t.is_dir() { 2 } else { 1 },
                    size,
                    mtime: 0,
                    mode: if t.is_dir() { 0o555 } else { 0o444 },
                    uid: file::ABSENT,
                    gid: file::ABSENT,
                    // (this server's nodes carry no id: a client names them by path)
                    ino: 0,
                    dev: 0,
                };
                // (the size travels in the reply's `a`)
                self.send(rq, txid, 0, size, &info.to_bytes());
            }
            op::READ | op::GETSIZE => {
                // (the text is read, and its size asked, through the stream the open gave: S4-SPEC section 7)
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                self.send(
                    rq,
                    txid,
                    rt::abi::status::Status::NotSupported.code(),
                    0,
                    &[],
                );
            }
            _ => {
                // writes, size changes, renames, unlinks: this tree is read-only
                close_ep(ep);
                self.send(rq, txid, denied, 0, &[]);
            }
        }
    }
}

/// A buffer that formatting writes into: it grows with `try_extend_from_slice`, and a refusal is a failed write (`ok` false), not an abort.
struct Out {
    v: FVec<u8>,
    ok: bool,
}

impl core::fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if self.v.try_extend_from_slice(s.as_bytes()).is_err() {
            self.ok = false;
            return Err(core::fmt::Error);
        }
        Ok(())
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(root_ch), Some(pidd)) = (env.handle(Role::ServiceFs), env.handle(Role::ServicePid))
    else {
        return 3;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 4;
    }
    let port = p.a1 as u64;
    let mut d = Procd {
        core: Core::new(
            port,
            POOL,
            file::MAX_MESSAGE,
            1,
            30_000,
            rt::service::Frame::File,
        ),
        job: env.handle(Role::Job),
        memd: env
            .handle(Role::ServiceMemd)
            .map(|ch| Backend::new(ch, 1, 256).or_abort("the memd backend")),
        memd_figures: None,
        memd_waiters: FMap::new(),
        snaps: FMap::new(),
        closing: svc::Closing::new(),
        next_snap: 1,
        pidd,
    };
    let Some(root_key) = d.core.add_conn(
        root_ch,
        svc::ROOT,
        Conn {
            node: Node::Root,
            rights: pr::READ | pr::ENUMERATE,
            key: 0,
            size: 0,
            snap: 0,
            me: 0,
            scope: 0,
        },
    ) else {
        return 5;
    };
    if let Some(c) = d.core.conn_mut(root_key) {
        c.key = root_key;
    }
    if let Some(ch) = d.memd.as_ref().map(|m| m.channel()) {
        if !d.core.watch_backend(ch, MEMD_KEY) {
            d.memd = None;
        }
    }
    service::run(&mut d)
}
