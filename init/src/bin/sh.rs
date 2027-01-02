//! The shell (S4e, S4-SPEC section 8; step SH4): `ish`, the native shell (`SHELL-SPEC.md`), running on this machine. It reads
//! lines from the console server's terminal socket and runs each with the `ish` evaluator over [`Os`], the host: starting a
//! program means the launcher with only what it needs (a descriptor bundle of its three standard
//! streams and working directory, writable where that may be written (OD495), `/dev`, a private `/tmp`, and for the programs named in
//! `/etc/trusted` a read-only root and their volumes). The stages of a pipeline are one
//! process group, and the foreground one is given the terminal (`tcsetpgrp`), so that its keys signal the whole of it (SGN10).
//!
//! The S4e behaviour the suite checks is kept by the evaluator's compatibility profile (`legacy`: `sh:` messages, one
//! `[exit N]` per failed stage, `cd` printing its own errors); work/ records what it papers over.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use ish::host::{
    Host, HostError, JobLine, JobRun, OpenMode, Pid, ProcIo, Stream, TermIn, WaitOutcome,
    STOPPED_STATUS,
};
use proto::console::{self as ctl, Control};
use proto::file::{flags, rights};
use proto::startup::{Role, Startup};
use rt::abi::rights::{ProcessRights, Rights};
use rt::abi::signals;
use rt::abi::status::Status;
use rt::fs::Fs;
use rt::io;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use shell_core::keys::EarlyKeys;
use shell_core::{may_pass_on, Held};

/// The exit code of a process the C library ended by `SIGPIPE`: `-(2000 + 13)` (`libc/src/sig.rs`, `terminate`).
const ENDED_BY_SIGPIPE: i32 = -2013;

const BANNER: &[u8] = b"riscv-os S4 ready\n";
const HELP: &str =
    "builtins: cd pwd exit help halt\nprograms: ls cat echo probe spin hog bomb ipchog\n";

/// What a `Stream` the shell hands to `ish` stands for (0, 1 and 2 are the terminal).
enum Obj {
    PipeR(u64),
    PipeW(u64),
    FileR {
        data: Vec<u8>,
        pos: usize,
    },
    FileW {
        path: String,
        /// The working directory `path` was given in, at the open: a `cd` afterwards does not move the file.
        dir: Vec<u8>,
        buf: Vec<u8>,
        append: bool,
        /// A program writes it through a socket the shell drains (`pumps_out`): the file is stored when that ends.
        piped: bool,
    },
}

/// A program's standard output redirected to a file: the shell holds the read end of a socket the program writes to and stores
/// what arrives when the program (every writer) is gone (UV8 follow-up, T126 item 2).
struct PumpOut {
    rd: u64,
    path: String,
    /// The working directory `path` was given in.
    dir: Vec<u8>,
    append: bool,
    /// Part of it is in the file: what follows is added to it.
    stored: bool,
    buf: Vec<u8>,
}

/// A program's standard input from a file: the shell feeds the write end of a socket and closes it at the end of the data.
struct PumpIn {
    wr: u64,
    data: Vec<u8>,
    pos: usize,
}

/// The machine, as `ish` sees it.
struct Os {
    /// The one port the shell waits on for its whole life (QDEF1): every spawn channel, signal channel, descendant, started program and pump is bound to it
    /// once, under its own key.
    port: u64,
    pumps_out: BTreeMap<u32, PumpOut>,
    pumps_in: BTreeMap<u32, PumpIn>,
    next_pump: u32,
    /// The buffer a spawn request is read into (`proto::spawn::MAX_BYTES`, made once).
    broker_buf: Vec<u8>,
    tty: u64,
    root: Fs,
    cwd: Fs,
    cwd_path: Vec<u8>,
    /// May the shell's programs write in `cwd_path` (OD495): what the server said when it was made the working directory.
    cwd_writable: bool,
    /// A connection to memfsd's root with every right, in the account all programs' accounts are under (`Role::FsRoot`): the
    /// source of each program's account on that server. `None` in a session without one (programs then get plain clones).
    full_root: Option<Fs>,
    launch: u64,
    ctl: u64,
    init_ch: u64,
    trusted: Vec<Trust>,
    /// A read connection to the service registry (volumes are opened as `vol-<name>`), if the session has one.
    registry: Option<Fs>,
    /// A writable connection to `/tmp`, where each program the shell starts gets a private directory that lasts as long as
    /// anything it started (D39), and a
    /// connection to the `/dev` server (UV2).
    tmp: Option<Fs>,
    dev: Option<Fs>,
    /// `/proc` (UV6): a connection to `procd`'s root, and the channel the shell tells it about its programs on.
    proc_root: Option<Fs>,
    /// The shell's connection to the process server (SGN6; 0: none, and then it starts no program): what it starts is reserved on it.
    pidd: u64,
    /// What it keeps of asking the process server for what it could not write.
    asked: rt::pid::Asked,
    /// The number of the last program's directory made (`j<n>`, never used again), and of its chain at the process server.
    jobs: u64,
    /// The private directory just made for the program being started, until the process server has the chain that says when it
    /// goes ([`Os::read_pushes`]): a start that fails before that removes it.
    new_tmp: Option<Vec<u8>>,
    txid: u32,
    inbuf: Vec<u8>,
    objs: BTreeMap<u32, Obj>,
    next_stream: u32,
    procs: BTreeMap<u32, u64>,
    /// What each started program was run as (argv joined), for the job table.
    cmdlines: BTreeMap<u32, String>,
    /// Pipelines the terminal stopped (Ctrl-Z) or `bg` set running again (SIG2): the job table of `jobs`, `fg` and `bg`.
    job_table: Vec<JobEntry>,
    next_job: u32,
    /// The number of the job `fg` brought back: if it is stopped again it keeps its number.
    resumed_job: Option<u32>,
    /// The session's profile (UV5): its program grants replace `/etc/trusted`, and its identity is in every program's environment.
    session_env: Vec<(String, String)>,
    /// The profile's quota (none without a profile or without a `quota` key): what each program's account at a file server may use.
    quota: Option<profile::Quota>,
    /// `confine` grants, innermost last: while set, programs get exactly these (and `.`, `/dev`, `/tmp`). Paths are as
    /// [`shell_core::grant_path`] keeps them.
    confined: Vec<Vec<(String, String)>>,
    /// Of each of those blocks: its number (`Host::block`) and the working directory it was entered in (resolved), which it
    /// reaches and which is returned to when it ends. `last_block`: the last number given.
    entered: Vec<(u64, Vec<u8>)>,
    last_block: u64,
    /// The terminal is in raw mode (the shell is editing a line); programs run with it cooked.
    raw: bool,
    /// Ctrl-C was reported while the shell was not looking (an event on the control channel).
    interrupt: bool,
    /// An interrupt event arrived with typed bytes still in the terminal socket: the bytes are read first, then the interrupt.
    late_interrupt: bool,
    /// There is a console server: interactive mode.
    interactive: bool,
    /// The shell's own PID and group.
    pid: u32,
    /// The process group that has the terminal in place of the shell's (0: the shell's has it), and the programs of the shell's in
    /// it, which make up the foreground job.
    fg_group: u32,
    fg_members: Vec<u32>,
    /// The group the stages of the pipeline being started join (0: the next stage makes one), and whether it is the foreground one.
    stage_group: u32,
    stage_fg: bool,
    /// Ctrl-C was typed as the foreground job was being started: the programs of `fg_members` from this index on have not had it,
    /// and get SIGINT when all of the job is there.
    early_int: Option<usize>,
    /// The same for the other keys that signal the foreground group ([`GROUP_KEYS`]).
    early_keys: EarlyKeys,
    /// A Ctrl-C was typed that the console server did not echo: the shell shows it if it reports it.
    unechoed: bool,
    /// The stages of the foreground pipeline are being started.
    starting: bool,
    /// How deep the shell's own code is in consuming the output of the foreground job (`Host::consuming`).
    consuming: u32,
    /// The terminal hung up: no more is read from it, and the shell ends when its foreground job has.
    hung: bool,
    /// [`Os::take_interrupt`] has said the hang-up.
    hung_said: bool,
    /// The terminal's news taken off its channel and not yet acted on (`ctl::owner`).
    news: u32,
    /// The programs of the shell's that are stopped, and by which signal: what the process server's child events say.
    stops: BTreeMap<u32, u32>,
    /// The jobs something happened to since the last prompt (by number).
    job_news: Vec<u32>,
    /// Programs of disowned jobs: reaped as they end, and nothing is said of them.
    disowned: alloc::collections::BTreeSet<u32>,
    /// Waited-for programs whose stop has been said.
    said_stopped: alloc::collections::BTreeSet<u32>,
    /// The console server's channel has closed, and that has been said.
    ctl_gone: bool,
    /// Programs may start programs (OD118): the default; each program's channel is below.
    spawn_grant: bool,
    /// The spawn channel of each running program, by pid, and the programs started by programs (the handle of each, by pid, indexed by the chain's root).
    chains: shell_core::chains::Chains<Broker, u64>,
    /// The broker made for the program being started (attached to its pid by the caller).
    pending_broker: Option<Broker>,
    /// A PID that asked for an `exec` (SGN9), to the chain id its new program is held under and a handle to that program: when the old
    /// process ends and the process server's PID is that program, the handle is the PID's from then on.
    execs: BTreeMap<u32, (u32, u64)>,
    /// The process group each program of a job behind the foreground was started in (`kill_job`); gone when it is reaped.
    job_groups: BTreeMap<u32, u32>,
    /// The chain ids of those new programs, to the PIDs.
    exec_ids: BTreeMap<u32, u32>,
    /// The next number for what is known by no PID (an `exec`'s program, the channel of a program that has ended): above every PID,
    /// so that it is none.
    next_exec: u32,
}

/// A volume granted to a trusted program (`/etc/trusted`, FS-SPEC section 6): the volume's name in the mount table, the
/// path it appears at in the program's namespace (`/mnt/<name>` unless the entry says otherwise) and whether it is read-only.
struct Grant {
    mount: Vec<u8>,
    vol: Vec<u8>,
    readonly: bool,
}

/// One line of `/etc/trusted`: `program [volume[:ro] | /path=volume[:ro]]...`. The program gets a read-only root; each volume
/// is opened from the registry as `vol-<volume>` and granted at its mount point.
struct Trust {
    name: Vec<u8>,
    grants: Vec<Grant>,
    /// The program gets a read-only root (`/etc/trusted` always gives one; a profile may not).
    root: bool,
    /// How many processes the program's job may hold: a profile entry's count, which only lowers the default (OD247); `/etc/trusted` has none.
    processes: Option<u16>,
}

/// How a program's standard streams are given: shell streams (a command line), or handles a program passed in a spawn request
/// (which move to the new program).
#[derive(Clone, Copy)]
enum Stdio {
    Streams(ProcIo),
    /// A spawn request's three handles, stdin, stdout, stderr, and the descriptor bundle (DSC2; 0: none), which the shell never opens: it is passed on as the
    /// role `Descriptors`.
    Handles([u64; 3], u64),
}

/// A spawn request's handles go away with a start that fails before it uses them.
fn drop_stdio(stdio: Stdio) {
    if let Stdio::Handles(h, bundle) = stdio {
        close_all(&h);
        if bundle != 0 {
            sys::handle_close(bundle);
        }
    }
}

/// The keys of what the shell watches on its one port (QDEF1): the top four bits say what, the low 32 are the pid (or the pump's number). Each object is bound
/// once, when it is made, and unbound when it goes; `KEY_WAIT` is the one-shot binding of what a caller waits for.
const KEY_SHIFT: u32 = 60;
const KEY_WAIT: u64 = 1 << KEY_SHIFT;
/// The stop watches, apart from the waits' own indices.
const KEY_STOP: u64 = KEY_WAIT | 0x8000_0000;
/// A program's spawn channel (READABLE, PEER_CLOSED; PEER_CLOSED only while a request waits for its strings).
const KEY_BROKER: u64 = 2 << KEY_SHIFT;
/// The connection to the process server (READABLE): what it says of the shell's programs.
const KEY_SIG: u64 = 3 << KEY_SHIFT;
/// A program a program started (TERMINATED).
const KEY_DESC: u64 = 4 << KEY_SHIFT;
/// A program the shell started (TERMINATED, once): what it leaves running is its chain's no more.
const KEY_PROC: u64 = 5 << KEY_SHIFT;
/// An output pump's socket (READABLE, PEER_CLOSED), and an input pump's (WRITABLE, PEER_CLOSED).
const KEY_PUMP_OUT: u64 = 6 << KEY_SHIFT;
const KEY_PUMP_IN: u64 = 7 << KEY_SHIFT;
/// The read request that reads a pending spawn request's strings (READABLE, `ONESHOT`): `advance` the broker's `PendingSpawn` (AVR5).
const KEY_TASK: u64 = 8 << KEY_SHIFT;
/// The terminal's control channel, bound for the shell's life: its news (`ctl::owner`) and its events wake whatever the shell waits in.
const KEY_CTL: u64 = 9 << KEY_SHIFT;
/// The most packets one look at the port takes (the first may wait; the rest are what is ready now).
const PACKETS_PER_PUMP: usize = 64;
/// `port_bind`'s ONESHOT flag: reported once, then disarmed until `port_rearm`.
fn abi_oneshot() -> u64 {
    rt::abi::port_flags::ONESHOT
}

/// A start refused with `status` while `what` was being done: the status the asking program is answered (`shell_core::refusal_status`) and the words.
fn refused(what: &str, status: impl Into<i32>) -> HostError {
    let status = status.into();
    HostError::Refused(
        shell_core::refusal_status(status),
        format!("{}", shell_core::refusal_text(what, status)),
    )
}

/// A builtin's I/O that could not be waited for because the shell's port had no room for a binding (rule 4: a refusal is a plain failure).
fn no_memory() -> HostError {
    refused("waiting for a pipe", Status::NoMemory.code())
}

/// Open the volume `name` in the registry. A name the registry lists is one a volume manager published for a configured volume: if its server is
/// restarting (the entry is stale) the open waits in the registry until it is back (OD420), and the first call is answered then. A name the registry
/// does not list is not known to be configured (a disk that is not there, a mistyped `/mnt/` name): the open fails at once.
fn open_volume_name(reg: &mut Fs, name: &[u8], fl: u16, want: u32) -> Result<Fs, rt::fs::FsError> {
    let listed = reg
        .read_dir()
        .is_ok_and(|es| es.iter().any(|e| e.name == name));
    if listed {
        reg.open_waiting(name, fl, want)
    } else {
        reg.open(name, fl, want)
    }
}

/// `open` asking for `want`, and without EXECUTE where the connection it is asked of has none: a shell serves what it is handed, and rights are never gained.
fn with_execute<T>(want: u32, mut open: impl FnMut(u32) -> Result<T, i32>) -> Result<T, i32> {
    match open(want) {
        Err(e) if e == Status::AccessDenied.code() && want & rights::EXECUTE != 0 => {
            open(want & !rights::EXECUTE)
        }
        other => other,
    }
}

/// Make a program's account from `src` (the volume may allow its clients less than the program's rights, as a read-only mount does:
/// then the account gets what the connection has). A refusal for want of room is the answer, at once (OD420, CONCURRENCY rule 4): no
/// event says that the server has room again, so nothing here waits for one, and a program that ended a moment ago is no reason to nap.
fn mint_account(src: &mut Fs, l: &svc::Limits) -> Result<Fs, i32> {
    let r = match src.account(
        l.conns,
        l.inflight,
        l.held_bytes,
        l.file_bytes_wire(),
        PROGRAM_RIGHTS,
    ) {
        Err(e) if e == Status::AccessDenied.code() => src.account_same_rights(l),
        other => other,
    };
    Ok(r?)
}

/// The rights of a program's account root (the shell's source for its connections): what any of them may have, a directory read and
/// written (the program's `/tmp`), never `PUBLISH`.
const PROGRAM_RIGHTS: u32 = rights::ALL & !rights::PUBLISH;

/// The rights a working directory that may be written is opened with (OD495).
const CWD_WRITE: u32 =
    rights::READ | rights::WRITE | rights::CREATE | rights::ENUMERATE | rights::EXECUTE;
/// A read-only connection made for a program: it reads, lists and runs (EXECUTE goes with READ, OD517).
const PROGRAM_READ: u32 = rights::READ | rights::ENUMERATE | rights::EXECUTE;

/// What a program holds in the file servers' accounts (T293, OD191): one account per server, minted by the shell from a root
/// connection it holds, with every connection of the program's namespace on that server derived from it (clone, open). The shell
/// keeps the account's root while the program runs: its children's accounts are made under it, so they are charged to it.
struct Accts {
    limits: svc::Limits,
    /// Accounts are being made (the shell's own opens, which are not a program's, make none).
    on: bool,
    /// On the memory filesystem: its root, in an account of its own.
    mem: Option<Fs>,
    /// On `/proc` (STR12: the renderings a program opens are charged to its account there): the root of `procd`, in an account of its own.
    proc: Option<Fs>,
    /// On each volume (by its registry name `vol-<name>`): the volume's root, in an account of its own.
    vols: Vec<(Vec<u8>, Fs)>,
}

impl Default for Accts {
    fn default() -> Accts {
        Accts {
            limits: svc::DEFAULT_LIMITS,
            on: false,
            mem: None,
            proc: None,
            vols: Vec::new(),
        }
    }
}

impl Accts {
    fn none() -> Accts {
        Accts::default()
    }
    /// Connections of its own in the accounts of `of` (`Clone`, which makes no account below them).
    fn share(&mut self, of: &mut Accts) -> Result<(), i32> {
        let same = |c: &mut Fs| {
            let mut clone = |w| c.clone_conn_bare(w).map_err(|e| e.status());
            match with_execute(PROGRAM_RIGHTS, &mut clone) {
                // (a read-only mount, `/proc` among them)
                Err(e) if e == Status::AccessDenied.code() => with_execute(PROGRAM_READ, clone),
                other => other,
            }
        };
        self.mem = of.mem.as_mut().map(same).transpose()?;
        self.proc = of.proc.as_mut().map(same).transpose()?;
        for (name, c) in &mut of.vols {
            let c = same(c)?;
            self.vols.push((name.clone(), c));
        }
        Ok(())
    }

    fn close(self) {
        if let Some(m) = self.mem {
            m.close();
        }
        if let Some(p) = self.proc {
            p.close();
        }
        for (_, v) in self.vols {
            v.close();
        }
    }
}

/// The shell's end of the spawn channel of one running program (OD118): what the program holds (so a child never holds more),
/// where it was started from.
struct Broker {
    /// The program this channel belongs to (a shell pid, or a descendant's; a number of its own once that program has ended).
    pid: u32,
    /// The program the shell's command line started, the root of this chain (0: that one has ended).
    root: u32,
    ch: u64,
    /// How many processes the program's job may hold (OD247): the profile's count for it, no more than its asker's; none is no limit of its own. What it
    /// starts gets no more.
    processes: Option<u16>,
    cwd_path: Vec<u8>,
    /// What the program holds in the file servers' accounts; its children's accounts are made under these.
    accts: Accts,
    /// Each mount in the program's namespace, whether it is writable and what it is made from.
    mounts: Vec<Held>,
    /// The `confine` grants the program was started under: what its children are confined to, not the shell's present block.
    confined: Option<Vec<(String, String)>>,
    /// The private `/tmp` directory of this chain (its root's: what a program starts, it shares it, so a script's files are
    /// visible to the programs it runs).
    tmp: Option<Vec<u8>>,
    /// The program's spawn request whose strings a read request (charged to the program's job, no thread) is reading from its VMO (T377, AVR5): the channel is not read again until it is answered.
    pending: Option<PendingSpawn>,
    /// The program's job (AVR4: the launcher's answer gave it, with MANAGE and TRANSFER only), the payer of what the shell reads on the program's behalf. 0 until the
    /// start has been answered. Shared with the programs an `exec` of the program, or of a `fork` child of it, started in it (SGN9);
    /// closed with the last of their brokers.
    job: Rc<Job>,
}

/// A program's job, by the handle the launcher gave (0: none yet).
#[derive(Default)]
struct Job(Cell<u64>);

impl Drop for Job {
    fn drop(&mut self) {
        if self.0.get() != 0 {
            sys::handle_close(self.0.get());
        }
    }
}

/// A spawn request waiting for its strings (T377, AVR5). The VMO is the program's, and its pager (or its own page that went to swap) may take as long as it likes, so the
/// shell reads it with **read requests** (`rt::aread::Reader`, a sequence of them of at most one message's size each), **charged to the asking program's job** (the handle
/// the launcher's answer gave, kept in its [`Broker`]) and bound on the shell's port under `KEY_TASK | pid`: the shell has no thread for it and goes on serving every other
/// program, and the program's channel is not read until this is answered. What the stall holds (the request's record and buffer, the strings' room) is the program's: one
/// request per program, which costs it one record and at most 64 KiB of buffer. The program closing its channel, or ending, drops this, which closes the request (the cancel);
/// the streams the request carried are closed with it.
struct PendingSpawn {
    reader: Option<rt::aread::Reader>,
    /// The strings' VMO the program sent (ours, only read), closed after the reader.
    vmo: u64,
    /// The request's message (the strings' length and the rest of the head are in it) and its three streams.
    msg: Vec<u8>,
    streams: Vec<u64>,
    /// The reply id of the request's call (`channel_read`'s `a3`, CALL2): the answer goes to it. 0: the program wrote its request and reads the reply.
    rid: u64,
}

impl Drop for PendingSpawn {
    fn drop(&mut self) {
        // (the request first: the cancel; then the VMO it read)
        self.reader = None;
        sys::handle_close(self.vmo);
        close_all(&self.streams);
    }
}

/// What a request's strings are, for `serve_spawn`.
enum Strings {
    /// Still in the program's VMO (the request as it arrived).
    Unread,
    /// Read by the read requests of a pending request.
    Read(Vec<u8>),
    /// The read of a pending request failed: the status to answer (QUOTA or NO_MEMORY keep the channel, anything else is a bad request: not a VMO, too short, no READ right).
    Failed(i32),
}

impl Broker {
    fn close(mut self) {
        // (a pending request is dropped first: its read request is charged to the job, which is closed after)
        self.pending = None;
        close_all(&[self.ch]);
        self.accts.close();
    }
}

/// A copy of a program's mounts, or `None` for want of memory.
fn held_copy(v: &[Held]) -> Option<Vec<Held>> {
    let mut out = Vec::new();
    out.try_reserve_exact(v.len()).ok()?;
    for h in v {
        out.push(h.try_clone().ok()?);
    }
    Some(out)
}

/// Add a namespace entry unless the asking program does not hold it; record it for the new program's own spawn grant.
fn ns_push(
    startup: &mut Startup,
    forward: &mut Vec<u64>,
    mounts: &mut Vec<Held>,
    allow: Option<&[Held]>,
    (name, source): (&[u8], &[u8]),
    ch: u64,
    writable: bool,
) -> Result<(), falloc::NoMemory> {
    if !may_pass_on(allow, name, source, writable) {
        sys::handle_close(ch);
        return Ok(());
    }
    // (a refusal closes the handle, and leaves nothing of the entry behind)
    let (Ok(held_name), Ok(held_source)) = (
        falloc::FVec::try_from_slice(name),
        falloc::FVec::try_from_slice(source),
    ) else {
        sys::handle_close(ch);
        return Err(falloc::NoMemory);
    };
    if forward.try_reserve(1).is_err() {
        sys::handle_close(ch);
        return Err(falloc::NoMemory);
    }
    if let Err(e) = startup.push_namespace(name, forward.len() as u32) {
        sys::handle_close(ch);
        return Err(e);
    }
    forward.push(ch);
    mounts.push(Held {
        name: held_name,
        writable,
        source: held_source,
    });
    Ok(())
}

fn parse_trust(line: &[u8]) -> Option<Trust> {
    let mut words = line
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|w| !w.is_empty());
    let name = words.next()?.to_vec();
    let mut grants = Vec::new();
    for w in words {
        let (path, vol) = match w.iter().position(|&b| b == b'=') {
            Some(i) => (Some(&w[..i]), &w[i + 1..]),
            None => (None, w),
        };
        let (vol, readonly) = match vol.strip_suffix(b":ro") {
            Some(v) => (v, true),
            None => (vol, false),
        };
        if vol.is_empty() {
            return None;
        }
        let mount = match path {
            Some(p) => p.to_vec(),
            None => [&b"/mnt/"[..], vol].concat(),
        };
        if !proto::startup::valid_prefix(&mount) || shell_core::reserved_mount(&mount) {
            return None;
        }
        grants.push(Grant {
            mount,
            vol: vol.to_vec(),
            readonly,
        });
    }
    Some(Trust {
        name,
        grants,
        root: true,
        processes: None,
    })
}

/// Remove the directory `name` of `parent` and everything below it (a dead program's scratch space).
fn remove_tree(parent: &mut Fs, name: &[u8], depth: u32) {
    if depth < 16 {
        let want = rights::READ | rights::WRITE | rights::CREATE | rights::ENUMERATE;
        if let Ok(mut d) = parent.open(name, flags::DIRECTORY, want) {
            if let Ok(list) = d.read_dir() {
                for e in list {
                    if e.is_dir {
                        remove_tree(&mut d, &e.name, depth + 1);
                    } else {
                        let _ = d.unlink(&e.name);
                    }
                }
            }
            d.close();
        }
    }
    let _ = parent.unlink(name);
}

/// Remove the private directory of the chain numbered `chain` (D39).
fn remove_chain_tmp(tmp: &mut Option<Fs>, chain: u64) {
    if let Some(t) = tmp.as_mut() {
        remove_tree(t, format!("j{chain}").as_bytes(), 0);
    }
}

fn say(tty: u64, bytes: &[u8]) {
    let _ = io::write_all(tty, bytes);
}

/// Duplicate with fewer rights (the original stays).
fn dup(h: u64, rights: u32) -> Option<u64> {
    let d = sys::handle_duplicate(h, rights);
    (d.status == 0).then_some(d.a1 as u64)
}

fn close_all(hs: &[u64]) {
    for &h in hs {
        sys::handle_close(h);
    }
}

/// What a start refused for its ABI says (AC1b): the text the user sees, and what the spawn service turns back into `ABI_MISMATCH`.
const ABI_MISMATCH_MSG: &str =
    "program was built for another ABI than this system's, or has no ABI note";

fn host_err(e: impl Into<i32>) -> HostError {
    let e = e.into();
    if e == proto::file::status::NOT_FOUND {
        HostError::NotFound
    } else {
        HostError::Other(format!("error {e}"))
    }
}

/// One entry of the shell's job table: a pipeline the terminal stopped, or one `bg` let go on.
struct JobEntry {
    id: u32,
    pids: Vec<u32>,
    /// Its process group.
    pgrp: u32,
    running: bool,
    /// The terminal mode the program had set when it was stopped.
    mode: Option<u8>,
    /// Its stop has been said.
    told: bool,
}

impl Os {
    fn say(&self, bytes: &[u8]) {
        say(self.tty, bytes);
    }

    /// Put the terminal in raw mode, where the shell edits the line itself and Ctrl-C is an event (no echo, no line
    /// editing in the console server).
    fn go_raw(&mut self) {
        self.settle_terminal();
        if self.interactive && !self.raw {
            self.raw = self.control(Control::SetMode(ctl::mode::ISIG), &[]);
        }
    }

    /// Give the terminal back to the console server's line discipline, for the programs the shell starts.
    fn go_cooked(&mut self) {
        if self.interactive && self.raw {
            self.control(Control::SetMode(ctl::mode::COOKED), &[]);
            self.raw = false;
        }
    }

    /// Take the news off the terminal's channel, and its events: what woke the port on [`KEY_CTL`], or what is there now.
    fn collect_ctl(&mut self) {
        if !self.interactive || self.ctl_gone {
            return;
        }
        let bits = sys::object_signals(self.ctl).a1 as u32 & ctl::owner::ALL;
        if bits != 0 {
            sys::object_signal(self.ctl, bits, 0);
        }
        // (kept whoever looked: it is said once)
        self.hung |= bits & ctl::owner::HANGUP != 0;
        // (of the last interrupt heard: an earlier one has had its say)
        if bits & ctl::owner::INTERRUPT != 0 {
            self.unechoed = bits & ctl::owner::SILENT != 0;
        }
        self.news |= bits;
        // (the window's size is asked for when it is wanted: what says it changed is only read off the channel)
        let mut rb = [0u8; 16];
        loop {
            let r = sys::channel_read(
                self.ctl,
                rb.as_mut_ptr(),
                rb.len(),
                core::ptr::null_mut(),
                0,
            );
            if r.status == 0 {
                continue;
            }
            // (the console server is gone: the terminal is too)
            if !matches!(r.status(), Some(Status::ShouldWait)) {
                self.ctl_gone = true;
                self.unwatch(KEY_CTL);
                self.hung = true;
                self.news |= ctl::owner::HANGUP;
            }
            return;
        }
    }

    /// The terminal's news (`proto::console::owner`), taken.
    fn owner_news(&mut self) -> u32 {
        self.collect_ctl();
        core::mem::take(&mut self.news)
    }

    /// Act on the terminal's news while something runs.
    fn hear(&mut self, news: u32) {
        // (a job that has the terminal has had its SIGINT from it: the key is news for the shell only when its own code runs)
        if news & ctl::owner::INTERRUPT != 0 {
            if self.starting {
                self.early_int.get_or_insert(self.fg_members.len());
            }
            if !self.foreground_runs() {
                self.interrupt = true;
            }
        }
        if self.starting {
            self.early_keys.hear(news, self.fg_members.len());
        }
        // (the escape key: the terminal has ended the foreground group; a program of the job's that has left the group is ended
        // here, by its handle)
        if news & ctl::owner::ESCAPE != 0 && self.foreground_runs() {
            self.kill_foreground();
        }
        if news & ctl::owner::HANGUP != 0 {
            self.interrupt = true;
        }
    }

    /// Look at the terminal without waiting.
    fn poll_ctl(&mut self) {
        let news = self.owner_news();
        self.hear(news);
    }

    /// Whether programs get process groups of their own and the terminal.
    fn job_control(&self) -> bool {
        self.interactive && self.pidd != 0
    }

    /// Whether `pid` is a program of the shell's that has not ended.
    fn runs(&mut self, pid: u32) -> bool {
        // (one that replaced itself by `exec` runs on under another handle, which this takes up)
        self.procs.contains_key(&pid) && self.ended(pid).is_none()
    }

    fn stopped(&self, pid: u32) -> bool {
        // (an ask for the server's word refused for room: nothing asks again until the next look, so the handle says)
        if self.asked.refused() {
            return self
                .procs
                .get(&pid)
                .is_some_and(|&h| sys::object_signals(h).a1 as u32 & signals::STOPPED != 0);
        }
        self.stops.contains_key(&pid)
    }

    fn foreground_runs(&mut self) -> bool {
        self.fg_members.clone().into_iter().any(|p| self.runs(p))
    }

    /// The terminal is the shell's again.
    fn take_terminal(&mut self) {
        if self.fg_group != 0 {
            // (the shell ignores SIGTTOU, so it takes it from the background)
            rt::pid::tcsetpgrp(self.pidd, self.pid, false).ok();
            self.fg_group = 0;
            self.fg_members.clear();
        }
    }

    /// Take the terminal back if the foreground job has ended.
    fn settle_terminal(&mut self) {
        if !self.foreground_runs() {
            self.take_terminal();
        }
    }

    /// A program of the pipeline being started, not yet made (the process server has its reservation): it joins the pipeline's
    /// group, or leads a new one, which gets the terminal if this is the foreground pipeline. An error: it could not be given its
    /// place, and is not to be started (no key would reach it).
    fn place(&mut self, pid: u32) -> Result<(), i32> {
        // (a group whose members have all gone cannot be joined: this one leads another)
        if self.stage_group == 0 || rt::pid::setpgid(self.pidd, pid, self.stage_group).is_err() {
            rt::pid::setpgid(self.pidd, pid, pid)?;
            self.stage_group = pid;
            if self.stage_fg {
                match rt::pid::tcsetpgrp(self.pidd, pid, false) {
                    Ok(()) => {
                        self.fg_group = pid;
                        self.fg_members.clear();
                        self.early_keys.regrouped();
                        self.early_int = self.early_int.map(|_| 0);
                        // (a Ctrl-C from before the group had the terminal reached the shell alone: the job gets it when it
                        // is all there)
                        let news = self.owner_news();
                        if news & ctl::owner::INTERRUPT != 0 {
                            self.early_int.get_or_insert(0);
                        }
                        self.hear(news & !ctl::owner::INTERRUPT);
                    }
                    // (a shell with no terminal: its jobs have groups and no foreground)
                    Err(proto::pid::status::NO_TERMINAL) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        // (only a job behind the foreground is remembered: a foreground stage may share its group with an outer pipeline's)
        if self.stage_fg {
            self.job_groups.remove(&pid);
        } else {
            self.job_groups.insert(pid, self.stage_group);
        }
        if self.stage_fg && self.fg_group != 0 {
            // (a Ctrl-C heard here went to the programs before this one; this one may have had it too, if it was typed since it joined)
            let news = self.owner_news();
            self.hear(news);
            self.fg_members.push(pid);
        }
        Ok(())
    }

    /// A foreground job the terminal has stopped goes on, when it cannot be left stopped: the shell's own code is reading it.
    fn keep_going(&mut self) {
        self.poll_ctl();
        // (only a stop of the foreground group, which is what a key makes: a program that left the group and was stopped for using
        // the terminal from the background would stop again at once)
        if self.fg_group == 0 || !self.job_stopped() {
            return;
        }
        let mut in_group = false;
        for p in self.fg_members.clone() {
            in_group |=
                self.runs(p) && rt::pid::getpg(self.pidd, p).is_ok_and(|g| g.0 == self.fg_group);
        }
        if in_group {
            self.signal_job(self.fg_group, &self.fg_members.clone(), 18);
        }
    }

    /// `sig` to a job: its group, and each of its programs, which may have left it or outlived it.
    fn signal_job(&mut self, pgrp: u32, pids: &[u32], sig: u32) {
        const SIGCONT: u32 = 18;
        // (what the server said before now is heard before the job goes on: a stop from before is not taken for a new one)
        if sig == SIGCONT {
            self.read_pushes();
        }
        if pgrp != 0 {
            rt::pid::kill(self.pidd, -(pgrp as i32), sig).ok();
        }
        for &p in pids {
            // (once each: those still in the group have had it)
            let had = pgrp != 0 && rt::pid::getpg(self.pidd, p).is_ok_and(|g| g.0 == pgrp);
            if !had && self.runs(p) {
                rt::pid::kill(self.pidd, p as i32, sig).ok();
            }
        }
        if sig == SIGCONT {
            for p in pids {
                self.forget_stop(*p);
            }
        }
    }

    /// SIGKILL to the foreground job.
    fn kill_foreground(&mut self) {
        // (never 0: that is the caller's own group, the shell's)
        if self.fg_group != 0 {
            rt::pid::kill(self.pidd, -(self.fg_group as i32), 9).ok();
        }
        for p in &self.fg_members {
            if let Some(&h) = self.procs.get(p) {
                sys::process_kill(h, -1);
                // (one that replaced itself by `exec` and left the group)
                if self.execs.contains_key(p) {
                    rt::pid::kill(self.pidd, *p as i32, 9).ok();
                }
            }
        }
    }

    /// Take the pending interrupt. A hang-up is one, said here once, so that a second look while cleaning up does not take it for a
    /// second one (J9); the waits and reads look at `hung` themselves.
    fn take_interrupt(&mut self) -> bool {
        let hang_up = self.hung && !core::mem::replace(&mut self.hung_said, true);
        core::mem::take(&mut self.interrupt) || hang_up
    }

    /// Whether the terminal has stopped the foreground job (SIG2): none of it runs and some of it is stopped.
    fn job_stopped(&mut self) -> bool {
        let mut any = false;
        for p in self.fg_members.clone() {
            if self.runs(p) {
                if !self.stopped(p) {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// Keep the stopped foreground job in the job table and take the terminal back.
    fn keep_stopped_job(&mut self) {
        let pids: Vec<u32> = self
            .fg_members
            .iter()
            .copied()
            .filter(|p| self.procs.contains_key(p))
            .collect();
        // the program's terminal mode goes with the job: `fg` puts it back
        let mode = self
            .control_query(Control::GetMode)
            .and_then(|m| u8::try_from(m).ok());
        let id = self.resumed_job.take().unwrap_or_else(|| {
            self.next_job += 1;
            self.next_job - 1
        });
        let name = self.job_name(&pids);
        self.say(format!("[{id}]+  Stopped  {name}\r\n").as_bytes());
        self.job_table.push(JobEntry {
            id,
            pids,
            pgrp: self.fg_group,
            running: false,
            mode,
            told: true,
        });
        self.take_terminal();
    }

    fn job_name(&self, pids: &[u32]) -> String {
        let names: Vec<&str> = pids
            .iter()
            .map(|p| self.cmdlines.get(p).map_or("?", |s| s.as_str()))
            .collect();
        names.join(" | ")
    }

    /// What the process server has said (never blocks): the stops and goings on of the shell's programs. Their ends are heard from their
    /// handles. And the ends of chains, whose directories go (D39).
    fn read_pushes(&mut self) {
        use rt::pid::Push;
        let mut heard: Vec<(u32, u32)> = Vec::new();
        let tmp = &mut self.tmp;
        // (an ask refused for room is made again at the next word of the server's)
        let _ = rt::pid::take(self.pidd, &self.asked, &mut |p| match p {
            Push::Stopped { child, sig, .. } => heard.push((child, sig)),
            Push::Continued { child, .. } => heard.push((child, 0)),
            // (D39: no process of the program's chain lives: its directory goes, with all in it)
            Push::ChainEnded { chain } => remove_chain_tmp(tmp, chain),
            _ => {}
        });
        for (child, sig) in heard {
            // (one already reaped leaves nothing behind for a later program of the same number)
            if sig != 0 && self.procs.contains_key(&child) {
                self.stops.insert(child, sig);
                // (a going on and a new stop may arrive as the stop alone)
                self.said_stopped.remove(&child);
            } else {
                self.forget_stop(child);
            }
            self.job_changed(child);
        }
    }

    /// Something happened to program `pid`: the job it is in may have stopped, gone on or ended.
    fn job_changed(&mut self, pid: u32) {
        if self.disowned.contains(&pid) {
            self.reap_disowned(pid);
            return;
        }
        let Some(at) = self.job_table.iter().position(|e| e.pids.contains(&pid)) else {
            return;
        };
        let pids = self.job_table[at].pids.clone();
        let stopped = self.all_stopped(&pids);
        let e = &mut self.job_table[at];
        e.running = !stopped;
        e.told &= stopped;
        self.job_news.push(e.id);
    }

    /// A program of a disowned job that has ended is reaped; one still running is left.
    fn reap_disowned(&mut self, pid: u32) {
        if self.ended(pid).is_some() {
            self.disowned.remove(&pid);
            self.forget_stop(pid);
            if let Some(h) = self.procs.remove(&pid) {
                self.reap(pid, h);
            }
        }
    }

    /// Whether none of `pids` runs and some of them is stopped.
    fn all_stopped(&mut self, pids: &[u32]) -> bool {
        let mut any = false;
        for &p in pids {
            if self.runs(p) {
                if !self.stopped(p) {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// Say what has happened to jobs behind: one that ended (and reap it) or stopped, once each. Only the jobs with news are looked at.
    fn tell_jobs(&mut self) {
        for id in core::mem::take(&mut self.job_news) {
            let Some(at) = self.job_table.iter().position(|e| e.id == id) else {
                continue;
            };
            let pids = self.job_table[at].pids.clone();
            let ended = pids
                .iter()
                .all(|&p| !self.procs.contains_key(&p) || self.ended(p).is_some());
            let name = self.job_name(&pids);
            if ended {
                let status = self.reap_job(&pids);
                self.job_table.remove(at);
                let state = match status {
                    0 => String::from("Done"),
                    n => format!("Done {n}"),
                };
                self.say(format!("[{id}]+  {state}  {name}\r\n").as_bytes());
            } else if !self.job_table[at].running && !self.job_table[at].told {
                self.job_table[at].told = true;
                self.say(format!("[{id}]+  Stopped  {name}\r\n").as_bytes());
            }
        }
    }

    fn forget_stop(&mut self, pid: u32) {
        self.stops.remove(&pid);
        self.said_stopped.remove(&pid);
    }

    /// While an ask for the process server's word was refused it tells of no further stop: every running program's handle is
    /// watched for stopping (or going on) instead. `None`: one could not be, and none is left bound.
    fn watch_stops(&mut self) -> Option<usize> {
        if !self.asked.refused() {
            return Some(0);
        }
        let mut bound = 0;
        for pid in self.procs.keys().copied().collect::<Vec<_>>() {
            if !self.runs(pid) {
                continue;
            }
            // (read after `runs`, which takes up the new handle of one that has replaced itself by `exec`)
            let Some(&h) = self.procs.get(&pid) else {
                continue;
            };
            let next = if self.stopped(pid) {
                signals::RESUMED
            } else {
                signals::STOPPED
            };
            if !self.watch(h, next, KEY_STOP | bound as u64) {
                self.unwatch_stops(bound);
                return None;
            }
            bound += 1;
        }
        Some(bound)
    }

    fn unwatch_stops(&self, bound: usize) {
        for i in 0..bound {
            self.unwatch(KEY_STOP | i as u64);
        }
    }

    /// A program that is being waited for and is in no job of the table's (a `spawn`ed one) has been stopped: said once, or its
    /// wait would be silent.
    fn say_stopped(&mut self, pid: u32) {
        if self.stopped(pid)
            && !self.job_table.iter().any(|e| e.pids.contains(&pid))
            && self.said_stopped.insert(pid)
        {
            let name = self.job_name(&[pid]);
            self.say(format!("sh: {name}: stopped\r\n").as_bytes());
        }
    }

    /// Reap every program of an ended job, keeping each status for a later `wait`; the job's is its last program's.
    fn reap_job(&mut self, pids: &[u32]) -> i32 {
        let mut status = 0;
        for &p in pids {
            self.forget_stop(p);
            if let Some(h) = self.procs.remove(&p) {
                status = self.reap(p, h);
            }
        }
        status
    }

    /// A lone Ctrl-D typed while a job ran, which the job did not read, is not the shell's end (T34). Anything typed with it is kept as
    /// it is: it is type-ahead.
    fn drop_lone_eof(&mut self) {
        if !self.interactive {
            return;
        }
        self.read_ahead();
        if self.inbuf.iter().all(|&b| b == proto::tty::EOF_BYTE) {
            self.inbuf.clear();
        }
    }

    /// Take whatever the terminal has for us right now, without waiting.
    fn read_ahead(&mut self) {
        loop {
            let mut buf = [0u8; 256];
            let r = sys::socket_read(self.tty, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(Status::Ok) if r.a1 > 0 => self.inbuf.extend_from_slice(&buf[..r.a1]),
                _ => return,
            }
        }
    }

    /// `GetMode` and `GetSize`: the console server's answer (its reply carries a value).
    fn control_query(&mut self, what: Control) -> Option<u32> {
        self.txid = self.txid.wrapping_add(1);
        let msg = ctl::encode(self.txid, what).ok()?;
        let (rb, n) = self.control_call(&msg, &[])?;
        let (_, st, v) = ctl::decode_reply_value(&rb[..n])?;
        (st == 0).then_some(v)
    }

    /// One request to the console server and its reply, a `channel_call` made once (OD421): the console's events share this channel and stay queued for the
    /// shell's own read, and the kernel gives the reply to this call by its reply id. It waits for the reply or the channel's PEER_CLOSED. `None`: the call failed,
    /// with the handles closed unless the request left with them.
    fn control_call(&mut self, msg: &[u8], handles: &[u64]) -> Option<([u8; 16], usize)> {
        let mut rb = [0u8; 16];
        match rt::rpc::call(self.ctl, msg, handles, &mut rb, &mut [], u64::MAX) {
            Ok((n, _)) => Some((rb, n)),
            Err(_) => {
                // (a refused request left them ours, a sent one left values that name nothing: closing is right in both cases)
                close_all(handles);
                None
            }
        }
    }

    fn control(&mut self, what: Control, handles: &[u64]) -> bool {
        self.txid = self.txid.wrapping_add(1);
        let Ok(msg) = ctl::encode(self.txid, what) else {
            close_all(handles);
            return false;
        };
        let Some((rb, n)) = self.control_call(&msg, handles) else {
            return false;
        };
        ctl::decode_reply(&rb[..n]).is_some_and(|(_, st)| st == 0)
    }

    /// The session's profile: the program grants and the identity it gives every program.
    fn load_profile(&mut self, text: &str) -> bool {
        let Ok(p) = profile::Profile::parse(text) else {
            return false;
        };
        self.trusted = p
            .programs
            .iter()
            .map(|(name, g)| Trust {
                name: name.as_bytes().to_vec(),
                root: g.root,
                processes: g.processes,
                grants: g
                    .mounts
                    .iter()
                    .map(|m| Grant {
                        mount: m.path.as_bytes().to_vec(),
                        vol: m.volume.as_bytes().to_vec(),
                        readonly: m.rights == profile::Rights::Read,
                    })
                    .collect(),
            })
            .collect();
        let Ok(env) = p.session_env() else {
            return false;
        };
        self.session_env = env
            .iter()
            .map(|(k, v)| (String::from(k.as_str()), String::from(v.as_str())))
            .collect();
        self.spawn_grant = p.spawn;
        // (the account each program gets at the file servers follows the session's quota, QDEF2)
        self.quota = p.quota.clone();
        true
    }

    fn load_trusted(&mut self) {
        if let Ok(mut f) = self.root.open(b"etc/trusted", 0, rights::READ) {
            if let Ok(data) = f.read_all() {
                self.trusted = data
                    .split(|&b| b == b'\n')
                    .filter(|l| !l.is_empty() && l[0] != b'#')
                    .filter_map(parse_trust)
                    .collect();
            }
            f.close();
        }
    }

    /// A program has ended: its exit code, its handle closed. Its `/tmp` goes when the last process of its chain has (D39).
    fn reap(&mut self, pid: u32, h: u64) -> i32 {
        self.job_groups.remove(&pid);
        let code = if sys::object_wait(h, signals::TERMINATED, 0).status == 0 {
            // (the one value `wait` keeps for "stopped" is no program's: `_exit(INT_MIN)`, or an end with no recorded code)
            (sys::process_exit_code(h).a1 as i64 as i32).max(STOPPED_STATUS + 1)
        } else {
            -1
        };
        // (a program on the C library's start ends by `SIGPIPE` as the signal it is: to the shell that is status 141, S4-SPEC section 8)
        let code = if code == ENDED_BY_SIGPIPE { 141 } else { code };
        let koid = sys::koids(h).a1 as u64;
        sys::handle_close(h);
        self.orphan_chain(pid);
        self.release_broker(pid);
        self.forget_exec(pid);
        // (waited for: the process server lets its entry go; one the shell did not start is its starter's to reap)
        if self.pidd != 0 {
            rt::pid::reap(self.pidd, pid, koid);
            // (D39: where this was the last of its chain, the directory is gone before the next command: the process server has
            // heard of the end before it answers this, and has written the news)
            rt::pid::sync(self.pidd, 0);
            self.read_pushes();
        }
        code
    }

    /// Watch `h` for `mask` on the shell's port under `key`. `false`: no room for the binding (the port's job, or the machine's budget, is out).
    fn watch(&self, h: u64, mask: u32, key: u64) -> bool {
        sys::port_bind(self.port, h, mask, key).status == 0
    }

    fn unwatch(&self, key: u64) {
        sys::port_unbind(self.port, key);
    }

    /// Give the broker made for a program just started its pid, and watch its channels. A broker that cannot be watched is closed (no room for a binding:
    /// the program finds its spawn channel closed, as it does for any resource the shell lacks).
    fn attach_broker(&mut self, pid: u32, root: u32) {
        if let Some(mut b) = self.pending_broker.take() {
            b.pid = pid;
            b.root = root;
            let id = u64::from(pid);
            let watched = self.watch(
                b.ch,
                signals::READABLE | signals::PEER_CLOSED,
                KEY_BROKER | id,
            );
            if watched {
                // (no room for the table entry: the broker's handles are closed, as when no room to watch them)
                if let Err((_, b)) = self.chains.insert_broker(pid, b) {
                    b.close();
                }
            } else {
                b.close();
            }
        }
    }

    /// A number for what the shell knows by no PID (never given again).
    fn new_id(&mut self) -> u32 {
        let id = self.next_exec;
        self.next_exec = self
            .next_exec
            .checked_add(1)
            .unwrap_or(proto::pid::PID_LIMIT);
        id
    }

    /// A program has ended. What the shell serves it (its spawn channel, with its accounts and mounts) is its `fork` children's too
    /// (D39): while any of them holds the channel, it is kept, under a number of its own (the PID may be given again) and belonging
    /// to no job, until the channel says that the last holder has gone ([`Os::serve_broker`] drops it then).
    fn release_broker(&mut self, pid: u32) {
        let Some(ch) = self.chains.broker(pid).map(|b| b.ch) else {
            return;
        };
        if sys::object_wait(ch, signals::PEER_CLOSED, 0).status == 0 {
            return self.drop_broker(pid);
        }
        let id = self.new_id();
        let Some(mut b) = self.chains.remove_broker(pid) else {
            return;
        };
        self.unwatch(KEY_BROKER | u64::from(pid));
        self.unwatch(KEY_TASK | u64::from(pid));
        (b.pid, b.root) = (id, 0);
        // (a request that waits for its strings is a child's: its read goes on under the new number)
        let watched = match b.pending.as_ref().and_then(|p| p.reader.as_ref()) {
            Some(r) => {
                rt::aread::bind(self.port, r, KEY_TASK | u64::from(id))
                    && self.watch(ch, signals::PEER_CLOSED, KEY_BROKER | u64::from(id))
            }
            None => self.watch(
                ch,
                signals::READABLE | signals::PEER_CLOSED,
                KEY_BROKER | u64::from(id),
            ),
        };
        if !watched {
            // (no room to watch it: closed, as at its start)
            self.unwatch(KEY_TASK | u64::from(id));
            b.close();
        } else if let Err((_, b)) = self.chains.insert_broker(id, b) {
            b.close();
        }
    }

    /// The spawn channel of `pid` closes (and with its handles, the bindings).
    fn drop_broker(&mut self, pid: u32) {
        if let Some(b) = self.chains.remove_broker(pid) {
            self.unwatch(KEY_TASK | u64::from(pid));
            b.close();
        }
    }

    /// A program a program started is gone (or ended): forget it everywhere.
    fn forget_desc(&mut self, id: u32) {
        if let Some(h) = self.chains.forget_desc(id) {
            sys::handle_close(h);
        }
        self.release_broker(id);
        // (a PID the shell holds nothing of, a forked child, has no old process for the shell to see end)
        if let Some(p) = self.exec_ids.remove(&id) {
            if !self.procs.contains_key(&p) && self.chains.desc(p).is_none() {
                self.forget_exec(p);
            }
        }
    }

    fn forget_exec(&mut self, pid: u32) {
        if let Some((id, h)) = self.execs.remove(&pid) {
            self.exec_ids.remove(&id);
            sys::handle_close(h);
        }
    }

    /// The process the shell holds for `pid` has ended: the handle of the one that has taken its place under the PID by `exec`, if one
    /// has (SGN9). The old process's end is then not the program's: only the process server's PID says whose it is.
    fn adopt(&mut self, pid: u32) -> Option<u64> {
        let &(id, new) = self.execs.get(&pid)?;
        let now = rt::pid::pidfd(self.pidd, pid).ok()?;
        let same = sys::koids(now).a1 == sys::koids(new).a1;
        sys::handle_close(now);
        if !same {
            return None;
        }
        self.execs.remove(&pid);
        self.exec_ids.remove(&id);
        Some(new)
    }

    /// [`Os::adopt`] for a program of the shell's own: its handle, its end's watch and the console server's list are the new process's.
    fn adopt_job(&mut self, pid: u32) -> bool {
        let Some(new) = self.adopt(pid) else {
            return false;
        };
        self.unwatch(KEY_PROC | u64::from(pid));
        if let Some(old) = self.procs.insert(pid, new) {
            sys::handle_close(old);
        }
        // (no room to watch it: `wait` still looks at the handle)
        let _ = sys::port_bind_flags(
            self.port,
            new,
            signals::TERMINATED,
            KEY_PROC | u64::from(pid),
            abi_oneshot(),
        );
        true
    }

    /// [`Os::adopt`] for a program a program started: its handle and its end's watch are the new process's.
    fn adopt_desc(&mut self, id: u32) -> bool {
        let Some(new) = self.adopt(id) else {
            return false;
        };
        let key = KEY_DESC | u64::from(id);
        self.unwatch(key);
        let Some(old) = self.chains.forget_desc(id) else {
            sys::handle_close(new);
            return true;
        };
        sys::handle_close(old);
        let root = self.chains.broker(id).map_or(0, |b| b.root);
        // (no room to record or watch it: it runs on, unknown to the shell)
        match self.chains.insert_desc(id, root, new) {
            Ok(()) => {
                let _ = self.watch(new, signals::TERMINATED, key);
            }
            Err((_, h)) => {
                sys::handle_close(h);
            }
        }
        true
    }

    /// The handle of a program of the shell's own that has ended: `None` while it runs, under the handle it had or a later one.
    fn ended(&mut self, pid: u32) -> Option<u64> {
        loop {
            let h = *self.procs.get(&pid)?;
            if sys::object_wait(h, signals::TERMINATED, 0).status != 0 {
                return None;
            }
            if !self.adopt_job(pid) {
                return Some(h);
            }
        }
    }

    /// A started program has ended: what it started and left running goes on, belonging to no job (a Ctrl-C, a hangup and the
    /// terminal are the jobs').
    fn orphan_chain(&mut self, root: u32) {
        while let Some((id, h)) = self.chains.pop_chain(root) {
            // (nor is what it asks for from here on)
            if let Some(b) = self.chains.broker_mut(id) {
                b.root = 0;
            }
            if let Err((_, h)) = self.chains.insert_desc(id, 0, h) {
                sys::handle_close(h); // (no room to keep it: it runs on, unknown to the shell)
                self.drop_broker(id);
            }
        }
    }

    /// Answer the spawn requests of one program (never blocks; at most a few per call, so a program that floods its channel cannot keep the shell from
    /// looking at anything else: the channel is still readable, and comes round again behind what else is ready). A program that closes its channel, or
    /// speaks the protocol wrongly, loses it.
    fn serve_broker(&mut self, pid: u32) {
        let Some(has_pending) = self.chains.broker(pid).map(|b| b.pending.is_some()) else {
            return;
        };
        let mut buf = core::mem::take(&mut self.broker_buf);
        if buf.is_empty() {
            buf = alloc::vec![0u8; proto::spawn::MAX_BYTES];
        }
        let mut served = 0;
        let mut keep = true;
        if has_pending {
            // (T377: the program's request waits for its strings: its channel is read no more until it is answered, so its requests keep their order; here it is
            // only looked at for the program leaving)
            keep = self.broker_open(pid);
            served = 4;
        }
        while keep && served < 4 {
            let mut hs = [0u64; proto::spawn::MAX_HANDLES + 1];
            let Some(ch) = self.chains.broker(pid).map(|b| b.ch) else {
                break;
            };
            let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len());
            match r.status() {
                Some(Status::Ok) => {}
                Some(Status::ShouldWait) => break,
                _ => {
                    // the program closed it, or sent what does not fit: no more requests from it
                    keep = false;
                    break;
                }
            }
            served += 1;
            if !self.answer_spawn(pid, &buf[..r.a1], &hs[..r.a2], r.a3 as u64) {
                keep = false;
                break;
            }
            if self.chains.broker(pid).is_some_and(|b| b.pending.is_some()) {
                break;
            }
        }
        self.broker_buf = buf;
        if !keep {
            self.drop_broker(pid);
        }
    }

    /// Take what is ready on the port and serve it, waiting for the first until `deadline` (0: not at all): the shell's one place of waiting (QDEF1). Each
    /// packet is one object that has something to be served, so the work is the objects that have news, never every program the shell holds. Returns the
    /// wait's status (`TIMED_OUT`: nothing came).
    fn pump(&mut self, deadline: u64) -> i32 {
        let mut w = sys::port_wait(self.port, deadline);
        let status = w.status;
        for _ in 0..PACKETS_PER_PUMP {
            if w.status != 0 {
                break;
            }
            let key = w.a1 as u64;
            self.dispatch(key, w.a2 as u32);
            // (what a caller waits for is bound level-triggered, and would come again behind whatever else is ready: the look ends at it, and the caller reads)
            if key & (0xf << KEY_SHIFT) == KEY_WAIT {
                break;
            }
            w = sys::port_wait(self.port, 0);
        }
        status
    }

    /// Serve what a packet says: the key names the object (a key no table has, from an object that has gone, is ignored).
    fn dispatch(&mut self, key: u64, observed: u32) {
        let id = key as u32;
        match key & (0xf << KEY_SHIFT) {
            KEY_BROKER => self.serve_broker(id),
            KEY_TASK => self.advance_pending(id),
            KEY_SIG => self.read_pushes(),
            KEY_DESC if observed & signals::TERMINATED != 0 => {
                if !self.adopt_desc(id) {
                    self.forget_desc(id);
                }
            }
            // (the root of a chain has ended, whether or not the shell has waited for it yet)
            KEY_PROC if observed & signals::TERMINATED != 0 => {
                if !self.adopt_job(id) {
                    if self.chains.has_chain(id) {
                        self.orphan_chain(id);
                    }
                    self.job_changed(id);
                }
            }
            KEY_CTL => self.collect_ctl(),
            KEY_PUMP_OUT => self.service_pump_out(id),
            KEY_PUMP_IN => self.service_pump_in(id),
            _ => {}
        }
    }

    /// Serve everything that is ready now, without waiting.
    fn serve(&mut self) {
        self.pump(0);
    }

    /// Wait on `h` for `mask`, or anything else the shell serves, and serve it; the shell never sits in a blocking read or write while a
    /// program of its own is waiting for it. `false`: the binding was refused for room, and nothing was waited for (no event would say that the
    /// room is back: the caller fails its I/O, NR15).
    fn serve_wait(&mut self, h: u64, mask: u32) -> bool {
        let Some(stops) = self.watch_stops() else {
            return false;
        };
        let bound = self.watch(h, mask, KEY_WAIT | 0xffff_ffff);
        if bound {
            self.pump(self.sleep_until(u64::MAX));
            self.unwatch(KEY_WAIT | 0xffff_ffff);
        }
        self.unwatch_stops(stops);
        bound
    }

    /// One request of a program, `rid` the reply id its call came with (0: a plain write).
    fn answer_spawn(&mut self, pid: u32, msg: &[u8], hs: &[u64], rid: u64) -> bool {
        self.serve_spawn(pid, msg, hs, Strings::Unread, rid)
    }

    /// The program's channel is open (no PEER_CLOSED): `false` if the program is gone, which ends its broker and with it the pending request (the `PendingSpawn`'s drop
    /// closes the read request, AVR5).
    fn broker_open(&self, pid: u32) -> bool {
        self.chains
            .broker(pid)
            .is_some_and(|b| sys::object_wait(b.ch, signals::PEER_CLOSED, 0).status != 0)
    }

    /// The read request of a program's pending spawn request completed (`KEY_TASK | pid`): take its result and go on, found by the key, never by a pass over the
    /// brokers. Another read is bound under the same key (or the binding armed again), or the strings are read and the request is served.
    fn advance_pending(&mut self, pid: u32) {
        let port = self.port;
        let key = KEY_TASK | u64::from(pid);
        let done = {
            let Some(p) = self.chains.broker_mut(pid).and_then(|b| b.pending.as_mut()) else {
                return;
            };
            let Some(reader) = p.reader.as_mut() else {
                return;
            };
            let a = reader.advance();
            match a.poll {
                core::task::Poll::Pending => {
                    let bound = if a.rebind {
                        rt::aread::bind(port, reader, key)
                    } else {
                        rt::aread::rearm(port, key)
                    };
                    // (no room to bind the next request: the read ends as a failed one, and the program is told)
                    if bound {
                        return;
                    }
                    Err(Status::NoMemory.code())
                }
                core::task::Poll::Ready(Ok(())) => Ok(reader.take().to_vec()),
                core::task::Poll::Ready(Err(c)) => Err(c),
            }
        };
        self.finish_pending(pid, done);
    }

    /// The program's pending request's read is over (its strings, or why not): the request is served now (T377).
    fn finish_pending(&mut self, pid: u32, strings: Result<Vec<u8>, i32>) {
        let Some(ch) = self.chains.broker(pid).map(|b| b.ch) else {
            return;
        };
        let Some(mut p) = self.chains.broker_mut(pid).and_then(|b| b.pending.take()) else {
            return;
        };
        // (the request is answered: its channel is read again, and the read request's end is no longer watched)
        self.unwatch(KEY_TASK | u64::from(pid));
        self.unwatch(KEY_BROKER | u64::from(pid));
        let ch_watched = self.watch(
            ch,
            signals::READABLE | signals::PEER_CLOSED,
            KEY_BROKER | u64::from(pid),
        );
        let strings = match strings {
            Ok(b) => Strings::Read(b),
            Err(c) => Strings::Failed(c),
        };
        let (msg, streams, rid) = (
            core::mem::take(&mut p.msg),
            core::mem::take(&mut p.streams),
            p.rid,
        );
        drop(p);
        let keep = self.serve_spawn(pid, &msg, &streams, strings, rid);
        // (no room to watch the channel again: the program loses it, as for any resource the shell lacks)
        if !(keep && ch_watched) {
            self.drop_broker(pid);
        }
    }

    fn serve_spawn(
        &mut self,
        asker: u32,
        msg: &[u8],
        hs: &[u64],
        strings: Strings,
        rid: u64,
    ) -> bool {
        let ch = self.chains.broker(asker).map_or(u64::MAX, |b| b.ch);
        let txid = proto::file::peek_txid(msg).unwrap_or(0);
        // (set when the asker's broker, and with it its channel, was closed for want of room: nothing is written to a number that may be reused)
        let gone = core::cell::Cell::new(false);
        // (a program whose asker cannot be given it is ended, not only let go of: SV2, as the launcher does)
        let end = |h: Option<u64>| {
            if let Some(x) = h {
                sys::process_kill(x, -1);
                sys::handle_close(x);
            }
        };
        let reply = |status: i32, pid: u32, h: Option<u64>| {
            if gone.get() {
                return end(h);
            }
            let Ok(m) = proto::spawn::encode_reply(txid, status, pid) else {
                // (no heap for the 16 bytes: the request stays unanswered; the program is not left)
                return end(h);
            };
            let hv: &[u64] = match &h {
                Some(x) => core::slice::from_ref(x),
                None => &[],
            };
            // (a call that has ended, CALLER_GONE, had the handles closed by the kernel)
            let st = rt::service::answer(ch, rid, &m, hv).status;
            if st != 0 && st != Status::CallerGone.code() {
                end(h);
            }
        };
        // (LLIM3: the strings of a request over the inline limit are in a VMO, its fourth handle: read here, once, and the handle closed)
        let block: Vec<u8>;
        let mut hs = hs;
        let req = match proto::spawn::decode_message(msg) {
            Ok(proto::spawn::Message::Spawn(r)) => r,
            Ok(proto::spawn::Message::SpawnSplit(head)) => {
                match strings {
                    // (the strings are read, in the thread of a pending request: `hs` are the three streams)
                    Strings::Read(b) => block = b,
                    Strings::Failed(c) => {
                        close_all(hs);
                        if c == Status::Quota.code() {
                            reply(proto::file::status::QUOTA, 0, None);
                            return true;
                        }
                        if c == Status::NoMemory.code() {
                            reply(Status::NoMemory.code(), 0, None);
                            return true;
                        }
                        reply(proto::file::status::BAD_REQUEST, 0, None);
                        return false;
                    }
                    Strings::Unread => {
                        if hs.len() != head.handle_count() {
                            close_all(hs);
                            reply(proto::file::status::BAD_REQUEST, 0, None);
                            return false;
                        }
                        // (T377, AVR5: the VMO is the program's, whatever backs it: read with read requests, charged to the asking program's job and bound on the shell's
                        // port, the request pending until the read has ended; the shell makes no thread and names no job of its own)
                        let vmo = hs[hs.len() - 1];
                        let streams = hs[..hs.len() - 1].to_vec();
                        let len = head.strings_len;
                        let key = u64::from(asker);
                        let payer = self.chains.broker(asker).map_or(0, |b| b.job.0.get());
                        let refuse = |st: i32, keep: bool| {
                            sys::handle_close(vmo);
                            close_all(&streams);
                            reply(st, 0, None);
                            keep
                        };
                        // (a program whose start gave no job, or strings over the limit: refused as a request the shell cannot take)
                        if payer == 0 || len > proto::startup::BLOCK_MAX {
                            return refuse(proto::file::status::BAD_REQUEST, false);
                        }
                        let sink = match rt::aread::Sink::to_vec(len as u64) {
                            Ok(sink) => sink,
                            Err(_) => return refuse(Status::NoMemory.code(), true),
                        };
                        let reader = match rt::aread::Reader::start(vmo, 0, len as u64, payer, sink)
                        {
                            Ok(r) => r,
                            // (the program's job cannot hold the request, or the machine has no room: refused as any the shell has no room for, never made to wait)
                            Err(c) if c == Status::Quota.code() => {
                                return refuse(proto::file::status::QUOTA, true)
                            }
                            Err(c) if c == Status::NoMemory.code() => {
                                return refuse(Status::NoMemory.code(), true)
                            }
                            // (not a VMO, no READ right, shorter than the strings: a bad request)
                            Err(_) => return refuse(proto::file::status::BAD_REQUEST, false),
                        };
                        // (the read request's end is bound under the broker's key, and the channel only for the program leaving: no room for either refuses the request,
                        // and the entry's drop closes the read request)
                        let pending = PendingSpawn {
                            reader: Some(reader),
                            vmo,
                            msg: msg.to_vec(),
                            streams,
                            rid,
                        };
                        self.unwatch(KEY_BROKER | key);
                        let bound = pending
                            .reader
                            .as_ref()
                            .is_some_and(|r| rt::aread::bind(self.port, r, KEY_TASK | key));
                        let armed = bound && self.watch(ch, signals::PEER_CLOSED, KEY_BROKER | key);
                        if armed {
                            if let Some(b) = self.chains.broker_mut(asker) {
                                b.pending = Some(pending);
                            }
                            return true;
                        }
                        self.unwatch(KEY_TASK | key);
                        self.unwatch(KEY_BROKER | key);
                        drop(pending);
                        // (a channel that cannot be watched again is a program the shell cannot hear: it loses its spawn channel)
                        let again = self.watch(
                            ch,
                            signals::READABLE | signals::PEER_CLOSED,
                            KEY_BROKER | key,
                        );
                        reply(proto::file::status::QUOTA, 0, None);
                        return again;
                    }
                }
                hs = &hs[..head.handle_count() - usize::from(head.in_vmo)];
                match head.with_strings(&block) {
                    Ok(r) => r,
                    Err(e) => {
                        close_all(hs);
                        let (st, keep) = e.refusal();
                        reply(st, 0, None);
                        return keep;
                    }
                }
            }
            Ok(proto::spawn::Message::Term { what, value, .. }) => {
                close_all(hs);
                // the terminal belongs to the foreground job: a program of its chains may read and set the mode and read the
                // size; the shell puts the mode back when the job ends
                let root = self.chains.broker(asker).map_or(0, |b| b.root);
                let (st, v) = if !self.interactive || !self.fg_members.contains(&root) {
                    (proto::file::status::BAD_REQUEST, 0)
                } else {
                    match what {
                        proto::spawn::TERM_GET_MODE => self
                            .control_query(Control::GetMode)
                            .map_or((proto::file::status::UNAVAILABLE, 0), |m| (0, m)),
                        proto::spawn::TERM_GET_SIZE => self
                            .control_query(Control::GetSize)
                            .map_or((proto::file::status::UNAVAILABLE, 0), |m| (0, m)),
                        proto::spawn::TERM_SET_MODE if value <= u32::from(ctl::mode::ALL) => {
                            if self.control(Control::SetMode(value as u8), &[]) {
                                (0, 0)
                            } else {
                                (proto::file::status::UNAVAILABLE, 0)
                            }
                        }
                        _ => (proto::file::status::BAD_REQUEST, 0),
                    }
                };
                reply(st, v, None);
                return true;
            }
            // (the arguments are over Linux's ARG_MAX or a string over MAX_ARG_STRLEN: the requester's `E2BIG`; the channel is fine)
            Err(e) if e.refusal().1 => {
                close_all(hs);
                reply(e.refusal().0, 0, None);
                return true;
            }
            Err(_) => {
                close_all(hs);
                reply(proto::file::status::BAD_REQUEST, 0, None);
                return false;
            }
        };
        if hs.len() != req.handle_count() {
            close_all(hs);
            reply(proto::file::status::BAD_REQUEST, 0, None);
            return false;
        }
        let mut extra = hs[proto::spawn::HANDLES..].iter().copied();
        // (DSC2: the bundle follows the three standard handles: one handle the shell never opens)
        let bundle = if req.bundle {
            extra.next().unwrap_or(0)
        } else {
            0
        };
        let root = self.chains.broker(asker).map_or(0, |b| b.root);
        if self.pidd != 0 && !req.pid && !req.exec {
            close_all(hs);
            reply(proto::file::status::BAD_REQUEST, 0, None);
            return true;
        }
        // (bytes, not text: a file name given to `xargs` or `find -exec` need not be UTF-8)
        let prog: Vec<u8> = req.prog.to_vec();
        let argv: Vec<Vec<u8>> = req.args.clone().map(|a| a.to_vec()).collect();
        let env: Vec<(Vec<u8>, Vec<u8>)> = req
            .env
            .clone()
            .filter_map(|e| {
                let at = e.iter().position(|&b| b == b'=')?;
                Some((e[..at].to_vec(), e[at + 1..].to_vec()))
            })
            .collect();
        if !shell_core::valid_command_name(&prog) {
            close_all(hs);
            reply(proto::file::status::NOT_FOUND, 0, None);
            return true;
        }
        // (lent to the start, which makes the new program's accounts under the asker's, and given back)
        let Some(mut b) = self.chains.remove_broker(asker) else {
            close_all(hs);
            reply(proto::file::status::UNAVAILABLE, 0, None);
            return false;
        };
        // (SGN6: the asker's own reservation of the new program's PID: its connection to the process server and the bind token. Made after
        // the last refusal that closes the handles itself, as it closes them when dropped)
        let registration = (req.pid || req.exec).then(|| rt::pid::Reservation {
            pid: 0,
            conn: extra.next().unwrap_or(0),
            token: if req.pid {
                extra.next().unwrap_or(0)
            } else {
                0
            },
        });
        // (SGN9: who is replacing itself is the process server's word for the connection sent, never the requester's)
        let exec_of = match (req.exec, &registration) {
            (true, Some(r)) => match rt::pid::exec_who(self.pidd, r.conn) {
                Ok(p) => Some(p),
                Err(_) => {
                    // (the connection and the token are among `hs`: closed once)
                    if let Some(mut r) = registration {
                        r.take_conn();
                        r.take_token();
                    }
                    close_all(hs);
                    if let Err((_, b)) = self.chains.insert_broker(asker, b) {
                        b.close();
                        return false;
                    }
                    reply(proto::file::status::BAD_REQUEST, 0, None);
                    return true;
                }
            },
            _ => None,
        };
        let started = self.start_with(
            &prog,
            &argv,
            &env,
            Stdio::Handles([hs[0], hs[1], hs[2]], bundle),
            Some(&mut b),
            registration,
            exec_of,
        );
        // (the broker was taken out above, so the table has room for it again; if it has not, the program's broker is closed: it can start no more)
        if let Err((_, b)) = self.chains.insert_broker(asker, b) {
            b.close();
            gone.set(true);
        }
        match started {
            Err(e) => {
                let st = match e {
                    HostError::NotFound => proto::file::status::NOT_FOUND,
                    // (no memory is the requester's ENOMEM, a limit its EAGAIN, as `posix_spawn` says on Linux; anything else is EIO: the status is a field)
                    HostError::Refused(st, _) => st,
                    _ => proto::file::status::UNAVAILABLE,
                };
                reply(st, 0, None);
            }
            Ok((ph, mut id)) => {
                if exec_of.is_some() {
                    id = self.new_id();
                }
                if let Err((_, ph)) = self.chains.insert_desc(id, root, ph) {
                    // (no room to record the program: it is ended and refused, as a start the machine has no room for)
                    if let Some(b) = self.pending_broker.take() {
                        b.close();
                    }
                    sys::process_kill(ph, -1);
                    sys::handle_close(ph);
                    self.drop_broker(id);
                    reply(Status::NoMemory.code(), 0, None);
                    return true;
                }
                // (a root that has ended meanwhile ends its chain: its binding is disarmed once it has fired)
                sys::port_rearm(self.port, KEY_PROC | u64::from(root));
                self.attach_broker(id, root);
                if exec_of.is_some() {
                    let job = self.chains.broker(asker).map(|b| b.job.clone());
                    if let (Some(job), Some(to)) = (job, self.chains.broker_mut(id)) {
                        to.job = job;
                    }
                }
                // (no room to watch the program: it is ended and refused, as a start the machine has no room for)
                let give = self
                    .watch(ph, signals::TERMINATED, KEY_DESC | u64::from(id))
                    .then(|| {
                        dup(
                            ph,
                            Rights::WAIT.0
                                | Rights::INSPECT.0
                                | ProcessRights::KILL.bits()
                                | ProcessRights::SUSPEND.bits()
                                | Rights::TRANSFER.0
                                // (an `exec`'s caller gives it to the process server, which asks for this)
                                | exec_of.map_or(0, |_| Rights::DUPLICATE.0),
                        )
                    })
                    .flatten();
                let give = give.filter(|_| {
                    let Some(p) = exec_of else {
                        return true;
                    };
                    // (held until the PID is seen to be this program, or the caller to go on without it)
                    let Some(h) = dup(ph, Rights::SAME.0) else {
                        return false;
                    };
                    // (an `exec` before this one that has not been taken up yet is, now: only the last is kept by PID)
                    // (by the table it is in: a `fork` child of a program is in neither)
                    if self.procs.contains_key(&p) {
                        self.adopt_job(p);
                    } else if self.chains.desc(p).is_some() {
                        self.adopt_desc(p);
                    }
                    self.forget_exec(p);
                    self.execs.insert(p, (id, h));
                    self.exec_ids.insert(id, p);
                    true
                });
                match give {
                    Some(g) => reply(0, if exec_of.is_some() { 0 } else { id }, Some(g)),
                    None => {
                        sys::process_kill(ph, -1);
                        self.forget_desc(id);
                        // (no room to watch it or to give its handle: no memory, the program's ENOMEM, as the interactive start says)
                        reply(Status::NoMemory.code(), 0, None)
                    }
                }
            }
        }
        true
    }

    /// How long a wait that has looked at the terminal's news may sleep: not at all if some was taken off its channel meanwhile.
    fn sleep_until(&self, deadline: u64) -> u64 {
        if self.news != 0 {
            0
        } else {
            deadline
        }
    }

    /// Sleep until something the shell serves happens: one of `extra`, a program's end, stop or going on, a spawn request, a pump's
    /// stream, the terminal's news, or `deadline`; what is ready is served.
    fn idle(&mut self, extra: &[(u64, u32)], deadline: u64) {
        let mut bound = 0;
        for (i, &(h, mask)) in extra.iter().enumerate() {
            if self.watch(h, mask, KEY_WAIT | i as u64) {
                bound = i + 1;
            }
        }
        // (not to be watched for want of room: as with the others, the wait goes on for what is watched)
        let stops = self.watch_stops().unwrap_or(0);
        self.pump(self.sleep_until(deadline));
        self.unwatch_stops(stops);
        for i in 0..bound {
            self.unwatch(KEY_WAIT | i as u64);
        }
    }

    /// [`Os::serve_wait`] on an input: `false`, having slept not at all, if it cannot be watched.
    fn idle_input(&mut self, h: u64) -> bool {
        self.serve_wait(h, signals::READABLE | signals::PEER_CLOSED)
    }

    /// Wait for the program of `h`, the rest of its job (an end, a stop, a going on), the terminal's news or what there is to serve.
    fn idle_on_job(&mut self, h: u64) {
        let mut on = alloc::vec![(h, signals::TERMINATED)];
        for p in self.fg_members.clone() {
            let runs = self.runs(p);
            if let Some(&m) = self.procs.get(&p).filter(|&&m| runs && m != h) {
                on.push((m, signals::TERMINATED));
            }
        }
        self.idle(&on, u64::MAX);
    }

    fn add_obj(&mut self, o: Obj) -> Stream {
        let id = self.next_stream;
        self.next_stream += 1;
        self.objs.insert(id, o);
        Stream(id)
    }

    /// The handle to forward to a program for one of its standard streams.
    fn forward_stream(&mut self, s: Stream, input: bool) -> Option<u64> {
        let (h, want) = match s.0 {
            0 if input => (
                self.tty,
                Rights::READ.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
            ),
            1 | 2 if !input => (
                self.tty,
                Rights::WRITE.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
            ),
            _ => match self.objs.get(&s.0)? {
                Obj::PipeR(h) if input => (
                    *h,
                    Rights::READ.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
                ),
                Obj::PipeW(h) if !input => (
                    *h,
                    Rights::WRITE.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
                ),
                Obj::FileW { .. } if !input => return self.pump_out(s.0),
                Obj::FileR { .. } if input => return self.pump_in(s.0),
                _ => return None,
            },
        };
        dup(h, want)
    }

    /// What a program the shell starts itself is given (OT3, OD498; S4-SPEC, amendment 2026-12-30 (seventh)): a descriptor bundle of its
    /// standard streams, the terminal marked as the terminal, and the working directory (its path from the root, and a duplicate of the
    /// connection `cwd`). One stream at both 1 and 2 (`>[2=1]`) is one description. Each stream is also given by its role, beside the
    /// bundle, until the roles are withdrawn (OT6). What is pushed to `forward` is the caller's to close; on an error the rest is closed here.
    fn hand_over(
        &mut self,
        io: ProcIo,
        (path, cwd): (&[u8], u64),
        startup: &mut Startup,
        forward: &mut Vec<u64>,
    ) -> Result<(), HostError> {
        let streams = [io.stdin, io.stdout, io.stderr];
        let mut std: [Option<rt::bundle::Stream>; 3] = [None; 3];
        let close_std = |std: &[Option<rt::bundle::Stream>; 3]| {
            // (one handle at two places is closed once)
            for (i, s) in std.iter().enumerate() {
                if let Some(s) = s {
                    if !std[..i].iter().flatten().any(|e| e.handle == s.handle) {
                        sys::handle_close(s.handle);
                    }
                }
            }
        };
        for i in 0..3 {
            let s = streams[i];
            let one = if i == 2 && s == streams[1] {
                std[1]
            } else {
                // (0 to 2 are the shell's own streams, which are its terminal)
                self.forward_stream(s, i == 0)
                    .map(|handle| rt::bundle::Stream {
                        handle,
                        tty: s.0 < 3,
                    })
            };
            let Some(one) = one else {
                close_std(&std);
                let which = if i == 0 { "input" } else { "output" };
                return Err(HostError::Other(format!(
                    "this {which} cannot be given to a program"
                )));
            };
            std[i] = Some(one);
        }
        let no_room = |what: &str| refused(what, Status::NoMemory.code());
        for (s, role) in std
            .iter()
            .flatten()
            .zip([Role::Stdin, Role::Stdout, Role::Stderr])
        {
            let Some(h) = dup(s.handle, Rights::SAME.0) else {
                close_std(&std);
                return Err(no_room("the program's standard streams"));
            };
            let at = forward.len() as u32;
            forward.push(h);
            if startup.push_role(role, at).is_err() {
                close_std(&std);
                return Err(no_room("the program's roles"));
            }
        }
        let Some(cwd) = dup(cwd, Rights::SAME.0) else {
            close_std(&std);
            return Err(no_room("the working directory for the program"));
        };
        // (the handles are the bundle's from here: closed there on an error)
        let b = rt::bundle::standard(std, Some((path, cwd)))
            .map_err(|_| no_room("the program's descriptors"))?;
        let at = forward.len() as u32;
        forward.push(b);
        if startup.push_role(Role::Descriptors, at).is_err() {
            return Err(no_room("the program's roles"));
        }
        Ok(())
    }

    /// A redirected output file for a program: a socket pair, the write end for the program, the read end drained by the shell.
    fn pump_out(&mut self, id: u32) -> Option<u64> {
        let s = sys::socket_create();
        if s.status != 0 {
            return None;
        }
        let (rd, wr) = (s.a1 as u64, s.a2 as u64);
        let fwd = dup(
            wr,
            Rights::WRITE.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
        );
        let mine = dup(rd, Rights::READ.0 | Rights::WAIT.0);
        close_all(&[rd, wr]);
        let (fwd, mine) = (fwd?, mine?);
        let n = self.next_pump;
        let Some(Obj::FileW {
            path,
            dir,
            append,
            piped,
            ..
        }) = self.objs.get_mut(&id)
        else {
            close_all(&[fwd, mine]);
            return None;
        };
        let out = PumpOut {
            rd: mine,
            path: path.clone(),
            dir: dir.clone(),
            append: *append,
            stored: false,
            buf: Vec::new(),
        };
        // (no room to watch the pump: the file is not redirected)
        if sys::port_bind(
            self.port,
            mine,
            signals::READABLE | signals::PEER_CLOSED,
            KEY_PUMP_OUT | u64::from(n),
        )
        .status
            != 0
        {
            close_all(&[fwd, mine]);
            return None;
        }
        *piped = true;
        self.next_pump += 1;
        self.pumps_out.insert(n, out);
        Some(fwd)
    }

    /// A redirected input file for a program: a socket pair, the read end for the program, the write end fed by the shell.
    fn pump_in(&mut self, id: u32) -> Option<u64> {
        let s = sys::socket_create();
        if s.status != 0 {
            return None;
        }
        let (rd, wr) = (s.a1 as u64, s.a2 as u64);
        let fwd = dup(
            rd,
            Rights::READ.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
        );
        let mine = dup(wr, Rights::WRITE.0 | Rights::WAIT.0);
        close_all(&[rd, wr]);
        let (fwd, mine) = (fwd?, mine?);
        let Some(Obj::FileR { data, pos }) = self.objs.get_mut(&id) else {
            close_all(&[fwd, mine]);
            return None;
        };
        let n = self.next_pump;
        if sys::port_bind(
            self.port,
            mine,
            signals::WRITABLE | signals::PEER_CLOSED,
            KEY_PUMP_IN | u64::from(n),
        )
        .status
            != 0
        {
            close_all(&[fwd, mine]);
            return None;
        }
        let rest = data[(*pos).min(data.len())..].to_vec();
        *pos = data.len();
        self.next_pump += 1;
        self.pumps_in.insert(
            n,
            PumpIn {
                wr: mine,
                data: rest,
                pos: 0,
            },
        );
        Some(fwd)
    }

    /// Move what a program has written to its redirected file, and store the file when its writers are all gone. Never blocks.
    fn service_pump_out(&mut self, n: u32) {
        let Some(p) = self.pumps_out.get_mut(&n) else {
            return;
        };
        let mut ended = false;
        loop {
            let mut buf = [0u8; 4096];
            let r = sys::socket_read(p.rd, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(Status::Ok) if r.a1 > 0 => p.buf.extend_from_slice(&buf[..r.a1]),
                Some(Status::ShouldWait) => break,
                _ => {
                    ended = true;
                    break;
                }
            }
        }
        if ended {
            if let Some(mut p) = self.pumps_out.remove(&n) {
                sys::handle_close(p.rd);
                self.store_pump(&mut p);
            }
        }
    }

    /// A program has ended: what has arrived of the redirected output is stored now, and what a writer it left behind sends later
    /// is added when that one closes (or the shell ends). Nothing is waited for.
    fn settle_pumps(&mut self) {
        self.service_pumps();
        for n in self.pumps_out.keys().copied().collect::<Vec<_>>() {
            if let Some(mut p) = self.pumps_out.remove(&n) {
                if self.store_pump(&mut p) {
                    self.pumps_out.insert(n, p);
                } else {
                    // (said once: what writes on finds nobody reading)
                    sys::handle_close(p.rd);
                }
            }
        }
    }

    /// Put what a pump holds into its file. `false`: it could not be, which has been said; nothing is tried again (part of it may
    /// be in).
    fn store_pump(&mut self, p: &mut PumpOut) -> bool {
        // (nothing to add: a file removed since is not made again)
        if p.stored && p.buf.is_empty() {
            return true;
        }
        core::mem::swap(&mut self.cwd_path, &mut p.dir);
        let done = self.store(&p.path, &p.buf, p.append);
        core::mem::swap(&mut self.cwd_path, &mut p.dir);
        if let Err(e) = &done {
            self.say(format!("sh: {}: {}\r\n", p.path, e.message()).as_bytes());
        } else {
            (p.stored, p.append) = (true, true);
            p.buf.clear();
        }
        done.is_ok()
    }

    /// Feed the program that reads a file; the pump ends with the data (or the reader).
    fn service_pump_in(&mut self, n: u32) {
        let Some(p) = self.pumps_in.get_mut(&n) else {
            return;
        };
        let mut done = false;
        while p.pos < p.data.len() {
            let r = sys::socket_write(p.wr, p.data[p.pos..].as_ptr(), p.data.len() - p.pos);
            match r.status() {
                Some(Status::Ok) if r.a1 > 0 => p.pos += r.a1,
                Some(Status::ShouldWait) => break,
                _ => {
                    done = true; // the program stopped reading
                    break;
                }
            }
        }
        if done || p.pos >= p.data.len() {
            if let Some(p) = self.pumps_in.remove(&n) {
                sys::handle_close(p.wr);
            }
        }
    }

    /// Every pump once (a program has ended and its output is wanted now, not when the pump's own packet comes round).
    fn service_pumps(&mut self) {
        for n in self.pumps_out.keys().copied().collect::<Vec<_>>() {
            self.service_pump_out(n);
        }
        for n in self.pumps_in.keys().copied().collect::<Vec<_>>() {
            self.service_pump_in(n);
        }
    }

    /// Store a redirected file; a failure is said on the terminal (the command has already run).
    fn store_reporting(&mut self, path: &str, bytes: &[u8], append: bool) {
        if let Err(e) = self.store(path, bytes, append) {
            self.say(format!("sh: {path}: {}\r\n", e.message()).as_bytes());
        }
    }

    /// The path as a root-relative path (no leading slash), resolved lexically against the working directory.
    fn rel_path(&self, path: &str) -> Result<Vec<u8>, HostError> {
        let abs = shell_core::resolve(&self.cwd_path, path.as_bytes()).map_err(|_| no_memory())?;
        Ok(abs.get(1..).unwrap_or_default().to_vec())
    }

    fn start(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
        io: ProcIo,
    ) -> Result<(u64, u32), HostError> {
        // (LLIM3, OD408: a command ish starts is held to the limits a program's request is: Linux's ARG_MAX and MAX_ARG_STRLEN, refused before anything starts)
        let pairs = env.iter().map(|(k, v)| k.len() + 1 + v.len());
        let strings = argv.iter().map(|a| a.len()).chain(pairs.clone());
        let too_long = strings.clone().any(|n| n >= proto::startup::ARG_STRLEN_MAX)
            || argv
                .first()
                .is_some_and(|p| p.len() >= proto::startup::ARG_STRLEN_MAX)
            || strings.fold(argv.first().map_or(1, |p| p.len() + 1), |n, l| {
                n.saturating_add(proto::startup::arg_cost(l))
            }) > proto::startup::ARG_MAX;
        if too_long {
            return Err(HostError::Other(String::from("argument list too long")));
        }
        let bytes: Vec<Vec<u8>> = argv.iter().map(|a| a.as_bytes().to_vec()).collect();
        let envb: Vec<(Vec<u8>, Vec<u8>)> = env
            .iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect();
        self.start_with(
            &bytes[0],
            &bytes,
            &envb,
            Stdio::Streams(io),
            None,
            None,
            None,
        )
    }

    /// Start a program. `parent` is the broker of the program that asked (a spawn request, OD118): the new program gets
    /// only what that program also holds, at no wider rights, and its working directory.
    #[allow(clippy::too_many_arguments)]
    fn start_with(
        &mut self,
        prog: &[u8],
        argv: &[Vec<u8>],
        env: &[(Vec<u8>, Vec<u8>)],
        stdio: Stdio,
        mut parent: Option<&mut Broker>,
        registration: Option<rt::pid::Reservation>,
        // SGN9: the PID this start is the `exec` of; then `registration` holds its new connection and no token.
        exec_of: Option<u32>,
    ) -> Result<(u64, u32), HostError> {
        // The program's account on the memory filesystem: made from the shell's full root, or (a program started by a program)
        // from its starter's own account, so that it is charged to it and the starter's limit holds for all that it starts.
        let mut accts = Accts {
            limits: shell_core::program_limits(
                profile::program_account(self.quota.as_ref()),
                parent.as_deref().map(|p| p.accts.limits),
            ),
            on: true,
            ..Accts::default()
        };
        let l = accts.limits;
        // (an `exec`'s program takes its caller's place: it uses the caller's accounts, so that a chain of them goes no deeper)
        if let (Some(_), Some(p)) = (exec_of, parent.as_deref_mut()) {
            if let Err(e) = accts.share(&mut p.accts) {
                drop_stdio(stdio);
                accts.close();
                return Err(refused("the program's accounts", e));
            }
            return self.finish_start(prog, argv, env, stdio, parent, registration, exec_of, accts);
        }
        let minted = match parent.as_deref_mut() {
            Some(p) => p.accts.mem.as_mut(),
            None => self.full_root.as_mut(),
        }
        .map(|src| mint_account(src, &l));
        match minted {
            Some(Ok(a)) => accts.mem = Some(a),
            Some(Err(e)) if shell_core::account_refusal_ends_start(e) => {
                drop_stdio(stdio);
                return Err(refused("an account on the memory filesystem", e));
            }
            _ => {}
        }
        // and on `/proc`, the same way (a program that opens many files there meets its own limit)
        let minted = match parent.as_deref_mut() {
            Some(p) => p.accts.proc.as_mut(),
            None => self.proc_root.as_mut(),
        }
        .map(|src| {
            // (`/proc` is read-only: the account's root has the rights the shell's connection to it has)
            src.account(
                l.conns,
                l.inflight,
                l.held_bytes,
                l.file_bytes_wire(),
                rights::READ | rights::ENUMERATE,
            )
            .map_err(i32::from)
        });
        match minted {
            Some(Ok(a)) => accts.proc = Some(a),
            Some(Err(e)) if shell_core::account_refusal_ends_start(e) => {
                drop_stdio(stdio);
                accts.close();
                return Err(refused("an account on /proc", e));
            }
            _ => {}
        }
        self.finish_start(prog, argv, env, stdio, parent, registration, exec_of, accts)
    }

    /// [`Os::start_with`] with the program's accounts made.
    #[allow(clippy::too_many_arguments)]
    fn finish_start(
        &mut self,
        prog: &[u8],
        argv: &[Vec<u8>],
        env: &[(Vec<u8>, Vec<u8>)],
        stdio: Stdio,
        parent: Option<&mut Broker>,
        registration: Option<rt::pid::Reservation>,
        exec_of: Option<u32>,
        mut accts: Accts,
    ) -> Result<(u64, u32), HostError> {
        let r = self.start_inner(
            prog,
            argv,
            env,
            stdio,
            parent,
            registration,
            exec_of,
            &mut accts,
        );
        match (&r, self.pending_broker.as_mut()) {
            // the broker keeps the program's accounts for its children
            (Ok(_), Some(b)) => b.accts = accts,
            _ => accts.close(),
        }
        r
    }

    /// The working directory `rel` for a program (OD495), and whether it may write there: writable where `ask_write` (its starter may write
    /// there, and no `confine` grant names it read-only) unless the server says the place is read-only, which it says with `AccessDenied`.
    /// Any other failure is the start's.
    fn cwd_conn(
        &mut self,
        accts: &mut Accts,
        rel: &[u8],
        ask_write: bool,
    ) -> Result<(Fs, bool), i32> {
        if ask_write {
            match self.mem_conn(accts, rel, CWD_WRITE) {
                Ok(c) => return Ok((c, true)),
                Err(e) if e == Status::AccessDenied.code() => {}
                Err(e) => return Err(e),
            }
        }
        let c = self.mem_conn(accts, rel, PROGRAM_READ)?;
        Ok((c, false))
    }

    /// Would a program of the shell's be given `rel` writable: the server's answer to the connection [`Os::cwd_conn`] asks for.
    fn may_write(&mut self, rel: &[u8]) -> bool {
        let Some(root) = self.full_root.as_mut() else {
            return false;
        };
        with_execute(CWD_WRITE, |w| {
            if rel.is_empty() {
                Ok(root.clone_conn(w)?)
            } else {
                Ok(root.open(rel, flags::DIRECTORY, w)?)
            }
        })
        .map(Fs::close)
        .is_ok()
    }

    /// What the `confine` blocks in force let the shell do by name at `path` (absolute): every one of them must reach it, and
    /// each must give it for a write. Outside every block, anything (the file server says the rest). **The one check of the
    /// shell's own actions; it goes, with its callers, when per-job namespaces exist (`work/S10-MANIFEST.md`).**
    fn reach(&self, path: &[u8]) -> Option<bool> {
        let mut write = true;
        for (grants, (_, entry)) in self.confined.iter().zip(&self.entered) {
            let grants = grants.iter().map(|(p, r)| (p.as_bytes(), r.as_bytes()));
            write &= shell_core::block_reach(entry, grants, path)?;
        }
        Some(write)
    }

    /// May the shell use `path` by name, to write it if `write`? Refused as a program would be.
    fn reached(&self, path: &str, write: bool) -> Result<(), HostError> {
        let abs = shell_core::resolve(&self.cwd_path, path.as_bytes()).map_err(|_| no_memory())?;
        match self.reach(&abs) {
            None => Err(HostError::NotFound),
            Some(false) if write => Err(HostError::Denied),
            Some(_) => Ok(()),
        }
    }

    /// A connection to `rel` (a path from the root; empty for the root itself) on the memory filesystem, in the program's account.
    fn mem_conn(&mut self, accts: &mut Accts, rel: &[u8], want: u32) -> Result<Fs, i32> {
        let src = match accts.mem.as_mut() {
            Some(a) => a,
            None => &mut self.root,
        };
        with_execute(want, |w| {
            if rel.is_empty() {
                Ok(src.clone_conn(w)?)
            } else {
                Ok(src.open(rel, flags::DIRECTORY, w)?)
            }
        })
    }

    /// The directory `name` of the shell's `/tmp` area, as a writable connection in the program's account.
    fn tmp_conn(&mut self, accts: &mut Accts, name: &[u8]) -> Result<Fs, i32> {
        let (dir, path) = match accts.mem.as_mut() {
            Some(a) => (a, [&b"tmp/"[..], name].concat()),
            None => match self.tmp.as_mut() {
                Some(t) => (t, name.to_vec()),
                None => return Err(proto::file::status::NOT_FOUND),
            },
        };
        with_execute(CWD_WRITE, |w| Ok(dir.open(&path, flags::DIRECTORY, w)?))
    }

    /// A connection to `sub` (empty: the root) of the volume `name` (`vol-<volume>`), in the program's account on that volume.
    /// The account is made once per program: from the volume's root as the registry opens it for a program the shell starts, from
    /// the starter's account on it for a program a program starts. A volume that makes no account (an old server, answering
    /// `AccessDenied`) gives a plain connection, which the launcher puts in an account of its own; a `BAD_REQUEST` is the server refusing
    /// the limits, and ends the start (T294).
    fn vol_conn(
        &mut self,
        accts: &mut Accts,
        mut parent: Option<&mut Broker>,
        name: &[u8],
        sub: &[u8],
        want: u32,
    ) -> Result<Fs, i32> {
        let l = accts.limits;
        if accts.on && !accts.vols.iter().any(|(n, _)| n == name) {
            let minted = match parent.as_mut() {
                Some(b) => b
                    .accts
                    .vols
                    .iter_mut()
                    .find(|(n, _)| n == name)
                    .map(|(_, p)| mint_account(p, &l)),
                None => match self.registry.as_mut() {
                    Some(r) => {
                        let mut c = with_execute(rights::ALL & !rights::PUBLISH, |w| {
                            Ok(open_volume_name(r, name, flags::DIRECTORY, w)?)
                        })?;
                        let a = mint_account(&mut c, &l);
                        c.close();
                        Some(a)
                    }
                    None => None,
                },
            };
            match minted {
                Some(Ok(p)) => accts.vols.push((name.to_vec(), p)),
                // no room for the account (or no memory): the program does not get an unaccounted connection
                Some(Err(e)) if shell_core::account_refusal_ends_start(e) => return Err(e),
                _ => {}
            }
        }
        if let Some((_, p)) = accts.vols.iter_mut().find(|(n, _)| n == name) {
            let mut go = |w: u32| -> Result<Fs, i32> {
                if sub.is_empty() {
                    Ok(p.clone_conn(w)?)
                } else {
                    Ok(p.open(sub, flags::DIRECTORY, w)?)
                }
            };
            // (the volume may allow less than the grant asks, and the open used to give what it allowed)
            return match with_execute(want, &mut go) {
                Err(e) if e == Status::AccessDenied.code() => with_execute(want & PROGRAM_READ, go),
                other => other,
            };
        }
        let reg = self
            .registry
            .as_mut()
            .ok_or(proto::file::status::NOT_FOUND)?;
        let mut v = with_execute(want, |w| {
            Ok(open_volume_name(reg, name, flags::DIRECTORY, w)?)
        })?;
        if sub.is_empty() {
            return Ok(v);
        }
        let r = with_execute(want, |w| Ok(v.open(sub, flags::DIRECTORY, w)?));
        v.close();
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        &mut self,
        prog: &[u8],
        argv: &[Vec<u8>],
        env: &[(Vec<u8>, Vec<u8>)],
        stdio: Stdio,
        mut parent: Option<&mut Broker>,
        registration: Option<rt::pid::Reservation>,
        exec_of: Option<u32>,
        accts: &mut Accts,
    ) -> Result<(u64, u32), HostError> {
        let allow: Option<Vec<Held>> = match parent.as_ref().map(|p| held_copy(&p.mounts)) {
            Some(Some(a)) => Some(a),
            Some(None) => {
                drop_stdio(stdio);
                return Err(no_memory());
            }
            None => None,
        };
        let mut mounts: Vec<Held> = Vec::new();
        let name = prog;
        if !shell_core::valid_command_name(name) {
            drop_stdio(stdio);
            return Err(HostError::Other(String::from("bad command name")));
        }
        let path: Vec<u8> = [&b"bin/"[..], name].concat();
        // (a file server with no memory to answer is no memory, not a missing program: ENOMEM and not ENOENT; a file that is open for writing is not run,
        // OD426: the requester's ETXTBSY)
        let no_image = |e: i32| {
            if shell_core::out_of_room(e) {
                refused("the program's image", e)
            } else if e == proto::file::status::TEXT_BUSY {
                HostError::Refused(
                    e,
                    format!("{}: text file busy", String::from_utf8_lossy(&path)),
                )
            } else {
                HostError::NotFound
            }
        };
        // (DL4: the exec form of the file, on a connection with no WRITE, which would itself be a writer. Where the shell's root has no EXECUTE the
        // answer is the plain File, which the launcher refuses)
        let mut file = with_execute(rights::READ | rights::EXECUTE, |w| {
            Ok(self.root.open(&path, 0, w)?)
        })
        .map_err(|e| {
            drop_stdio(stdio);
            no_image(e)
        })?;
        let image = file.get_vmo_exec();
        file.close();
        let (vmo, offset, len) = image.map_err(|e| {
            drop_stdio(stdio);
            no_image(e.status())
        })?;
        let want = PROGRAM_READ;
        let trust = self.trusted.iter().position(|t| t.name == name);
        let trusted = trust.is_some_and(|t| self.trusted[t].root);
        // (the working directory is always a path from the memory filesystem's root: `chdir` opens it that way)
        let cwd_path = match parent.as_deref() {
            Some(p) => p.cwd_path.clone(),
            None => self.cwd_path.clone(),
        };
        // (what a spawn request carries: the three standard streams and, unopened, the descriptor bundle (DSC2). The shell's own programs get theirs
        // below, once the working directory's connection is open, which goes in their bundle)
        let (mut forward, bundle) = match stdio {
            Stdio::Handles(std, b) => (std.to_vec(), b),
            Stdio::Streams(_) => (Vec::new(), 0),
        };
        if bundle != 0 {
            forward.push(bundle);
        }
        // (QDEF1: a connection or a directory the program is owed and the machine had no room to make refuses the start, as no memory or a limit; it is never
        // started without it. What is refused for another reason, a server that is not there, still leaves the mount out)
        macro_rules! refuse_room {
            ($what:expr, $e:expr) => {{
                sys::handle_close(vmo);
                close_all(&forward);
                return Err(refused($what, $e));
            }};
        }
        let mut startup = Startup::default();
        {
            let mut built = true;
            if let Stdio::Handles(..) = stdio {
                built = [(Role::Stdin, 0), (Role::Stdout, 1), (Role::Stderr, 2)]
                    .iter()
                    .all(|&(r, i)| startup.push_role(r, i).is_ok());
                if bundle != 0 {
                    built = built && startup.push_role(Role::Descriptors, 3).is_ok();
                }
            }
            if argv.is_empty() {
                built = built && startup.push_arg(prog).is_ok();
            }
            for a in argv.iter() {
                built = built && startup.push_arg(a).is_ok();
            }
            if !built {
                refuse_room!("the program's startup message", Status::NoMemory.code());
            }
        }
        // the environment the shell passes (its `$env` binding, A2), then the working directory as a path: the libc's
        // `getcwd`, and `..` that climbs, start from it
        for (k, v) in env {
            // (the working directory is added below: the startup message holds few strings, and one said twice costs one)
            if k != b"PWD" && startup.push_var(k, v).is_err() {
                refuse_room!("the program's environment", Status::NoMemory.code());
            }
        }
        if startup.push_var(b"PWD", &cwd_path).is_err() {
            refuse_room!("the program's environment", Status::NoMemory.code());
        }
        // (OD495: a program's program may write where its starter may; one of the shell's, where no `confine` block says otherwise)
        let ask_write = match allow.as_deref() {
            Some(held) => held.iter().any(|m| m.name[..] == *b"." && m.writable),
            None => self.reach(&cwd_path) == Some(true),
        };
        let cwd = self.cwd_conn(accts, &cwd_path[1..], ask_write);
        let root = if trusted {
            Some(self.mem_conn(accts, b"", want))
        } else {
            None
        };
        match cwd {
            Ok((c, writable)) => {
                if let Stdio::Streams(io) = stdio {
                    if let Err(e) =
                        self.hand_over(io, (&cwd_path, c.ch), &mut startup, &mut forward)
                    {
                        sys::handle_close(vmo);
                        close_all(&forward);
                        c.close();
                        if let Some(Ok(r)) = root {
                            r.close();
                        }
                        return Err(e);
                    }
                }
                if ns_push(
                    &mut startup,
                    &mut forward,
                    &mut mounts,
                    None,
                    (b".", b""),
                    c.ch,
                    writable,
                )
                .is_err()
                {
                    if let Some(Ok(r)) = root {
                        r.close();
                    }
                    refuse_room!("a namespace entry", Status::NoMemory.code());
                }
            }
            Err(e) => {
                sys::handle_close(vmo);
                close_all(&forward);
                if let Some(Ok(r)) = root {
                    r.close();
                }
                return Err(if shell_core::out_of_room(e) {
                    refused("opening the working directory", e)
                } else {
                    HostError::Other(String::from("could not open the working directory"))
                });
            }
        }
        let confined = match parent.as_ref() {
            Some(p) => p.confined.clone(),
            None => self.confined.last().cloned(),
        };
        let root = if confined.is_some() {
            if let Some(Ok(r)) = root {
                r.close();
            }
            None
        } else {
            root
        };
        match root {
            Some(Ok(r)) => {
                if ns_push(
                    &mut startup,
                    &mut forward,
                    &mut mounts,
                    allow.as_deref(),
                    (b"/", b""),
                    r.ch,
                    false,
                )
                .is_err()
                {
                    refuse_room!("a namespace entry", Status::NoMemory.code());
                }
            }
            Some(Err(e)) => {
                sys::handle_close(vmo);
                close_all(&forward);
                return Err(if shell_core::out_of_room(e) {
                    refused("opening the root directory", e)
                } else {
                    HostError::Other(String::from("could not open the root directory"))
                });
            }
            None => {}
        }
        // `/dev` for everyone, and a private `/tmp` for the length of this run (USER-VIEW-SPEC section 7): a fresh directory
        // only this program holds a connection to, removed when the job ends
        if let Some(d) = self.dev.as_mut() {
            match d.clone_conn(rights::READ | rights::WRITE | rights::ENUMERATE) {
                Ok(c) => {
                    if ns_push(
                        &mut startup,
                        &mut forward,
                        &mut mounts,
                        allow.as_deref(),
                        (b"/dev", b""),
                        c.ch,
                        true,
                    )
                    .is_err()
                    {
                        refuse_room!("a namespace entry", Status::NoMemory.code());
                    }
                }
                Err(e) if shell_core::out_of_room(i32::from(e)) => {
                    refuse_room!("a connection to /dev", e)
                }
                Err(_) => {}
            }
        }
        if let Some(d) = accts.proc.as_mut().or(self.proc_root.as_mut()) {
            match d.clone_conn(rights::READ | rights::ENUMERATE) {
                Ok(c) => {
                    if ns_push(
                        &mut startup,
                        &mut forward,
                        &mut mounts,
                        allow.as_deref(),
                        (b"/proc", b""),
                        c.ch,
                        false,
                    )
                    .is_err()
                    {
                        refuse_room!("a namespace entry", Status::NoMemory.code());
                    }
                }
                Err(e) if shell_core::out_of_room(i32::from(e)) => {
                    refuse_room!("a connection to /proc", e)
                }
                Err(_) => {}
            }
        }
        let mut chain_tmp: Option<Vec<u8>> = parent.as_ref().and_then(|p| p.tmp.clone());
        // (D39: the number of the chain to reserve the program's PID in, when a directory is made for it)
        let mut chain: Option<u64> = None;
        let shared = chain_tmp.is_some();
        // A program started with a new scope has a `/run` of its own (SKT6, OD442 (9)): a directory `run` of its private `/tmp` directory, made with it, so that it goes when
        // that does. The sandboxing command that starts a new scope is `confine` (its programs are reserved with `NEW_SCOPE`, below). Every other program uses its session's `/run`, below.
        let new_scope = confined.is_some();
        let mut own_run: Option<Fs> = None;
        if shared && may_pass_on(allow.as_deref(), b"/tmp", b"", true) {
            // a program started by a program shares its chain's directory (the root's)
            let name = chain_tmp.clone().unwrap_or_default();
            let opened = match self.tmp_conn(accts, &name) {
                Ok(c) => Some(c),
                Err(e) if shell_core::out_of_room(e) => {
                    refuse_room!("a connection to the chain's /tmp", e)
                }
                Err(_) => None,
            };
            if let Some(c) = opened {
                // (its chain's `/run`, if the chain has one of its own: made with the root's `/tmp`)
                if new_scope {
                    match self.tmp_conn(accts, &[&name[..], b"/run"].concat()) {
                        Ok(r) => own_run = Some(r),
                        Err(e) if shell_core::out_of_room(e) => {
                            c.close();
                            refuse_room!("a connection to the chain's /run", e)
                        }
                        Err(_) => {}
                    }
                }
                if ns_push(
                    &mut startup,
                    &mut forward,
                    &mut mounts,
                    allow.as_deref(),
                    (b"/tmp", b""),
                    c.ch,
                    true,
                )
                .is_err()
                {
                    if let Some(r) = own_run.take() {
                        r.close();
                    }
                    refuse_room!("a namespace entry", Status::NoMemory.code());
                }
            }
        } else if parent.is_none()
            && self.tmp.is_some()
            && may_pass_on(allow.as_deref(), b"/tmp", b"", true)
        {
            // (only a program of the shell's own gets one: what a program starts is in its chain, or has no `/tmp`)
            // (a program whose working directory is the shell's `/tmp` or `/` can make names there, OD495: a number whose name is taken
            // is passed over, each once, so there are no more tries than names that were made)
            let (name, made) = loop {
                self.jobs += 1;
                let name = format!("j{}", self.jobs).into_bytes();
                match self.tmp.as_mut().map(|t| t.mkdir(&name)) {
                    Some(Ok(_)) => break (name, true),
                    Some(Err(e)) if i32::from(e) == proto::file::status::EXISTS => {}
                    Some(Err(e)) if shell_core::out_of_room(i32::from(e)) => {
                        refuse_room!("making the program's /tmp", e)
                    }
                    _ => break (name, false),
                }
            };
            let opened = if made {
                match self.tmp_conn(accts, &name) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        if let Some(t) = self.tmp.as_mut() {
                            let _ = t.unlink(&name);
                        }
                        if shell_core::out_of_room(e) {
                            refuse_room!("a connection to the program's /tmp", e)
                        }
                        None
                    }
                }
            } else {
                None
            };
            if let Some(mut c) = opened {
                // a new scope's own `/run`: a directory of this one (it goes with it), and a connection to it
                if new_scope {
                    let made_run = match c.mkdir(b"run") {
                        Ok(()) => self.tmp_conn(accts, &[&name[..], b"/run"].concat()),
                        Err(e) => Err(i32::from(e)),
                    };
                    match made_run {
                        Ok(r) => own_run = Some(r),
                        // (only a want of room refuses the start; any other refusal leaves the mount out, as for the program's `/tmp`)
                        Err(e) if shell_core::out_of_room(e) => {
                            c.close();
                            if let Some(t) = self.tmp.as_mut() {
                                remove_tree(t, &name, 0);
                            }
                            refuse_room!("making the program's /run", e)
                        }
                        Err(_) => {}
                    }
                }
                if ns_push(
                    &mut startup,
                    &mut forward,
                    &mut mounts,
                    allow.as_deref(),
                    (b"/tmp", b""),
                    c.ch,
                    true,
                )
                .is_err()
                {
                    // (the directory was made for this program: it goes too, and what is in it)
                    if let Some(r) = own_run.take() {
                        r.close();
                    }
                    if let Some(t) = self.tmp.as_mut() {
                        remove_tree(t, &name, 0);
                    }
                    refuse_room!("a namespace entry", Status::NoMemory.code());
                }
                chain_tmp = Some(name.clone());
                chain = Some(self.jobs);
                self.new_tmp = Some(name);
            }
        }
        // `/run`: where programs bind the sockets they name (SKT6, OD434). A program started with a new scope has one of its own, made above; every other program, a program in the
        // default confined namespace included, uses its session's (OD442 (9)).
        {
            let run = if new_scope {
                own_run.take()
            } else {
                let want = rights::READ | rights::WRITE | rights::CREATE | rights::ENUMERATE;
                match self.mem_conn(accts, b"run", want) {
                    Ok(c) => Some(c),
                    Err(e) if shell_core::out_of_room(e) => {
                        refuse_room!("a connection to /run", e)
                    }
                    Err(_) => None,
                }
            };
            if let Some(c) = run {
                if ns_push(
                    &mut startup,
                    &mut forward,
                    &mut mounts,
                    allow.as_deref(),
                    (b"/run", b""),
                    c.ch,
                    true,
                )
                .is_err()
                {
                    refuse_room!("a namespace entry", Status::NoMemory.code());
                }
            }
        }
        // the volumes this program is granted, opened now from the registry (retrying while the volume manager brings a
        // restarted volume server back)
        if let Some(grants) = &confined {
            // `confine`: exactly the grants, opened now, each as narrow as asked
            for (path, rw) in grants {
                let writable = rw.contains('w');
                // (`.` is the working directory's mount, made above with the rights this grant leaves it. A grant that names the working
                // directory as `/tmp`, `/dev` or `/proc` is that mount alone: the program's own is at the name already. A program's
                // program has its chain's `/tmp`; an `rw` grant of `/tmp` was accepted as the working directory and may be met after a
                // `cd`, when the program's own `/tmp` answers for it. `/run` is never a grant's: the scope's own is made above, and the session's
                // is not the scope's to be granted)
                let own = matches!(path.as_str(), "/tmp" | "/dev" | "/proc");
                if path == "."
                    || path == "/run"
                    || (path == "/tmp" && (parent.is_some() || writable))
                    || (own && shell_core::names_cwd(path.as_bytes(), &cwd_path))
                {
                    continue;
                }
                if !may_pass_on(allow.as_deref(), path.as_bytes(), b"", writable) {
                    continue;
                }
                match self.open_grant_in(accts, parent.as_deref_mut(), path, rw) {
                    Ok(f) => {
                        if ns_push(
                            &mut startup,
                            &mut forward,
                            &mut mounts,
                            allow.as_deref(),
                            (path.as_bytes(), b""),
                            f.ch,
                            writable,
                        )
                        .is_err()
                        {
                            refuse_room!("a namespace entry", Status::NoMemory.code());
                        }
                    }
                    Err(e) => {
                        sys::handle_close(vmo);
                        close_all(&forward);
                        // (a refusal for want of room keeps its status)
                        return Err(match e {
                            HostError::Refused(..) => e,
                            e => HostError::Other(format!("confine: {path}: {}", e.message())),
                        });
                    }
                }
            }
        }
        if let (Some(t), None) = (trust, &confined) {
            for g in 0..self.trusted[t].grants.len() {
                let (mount, vol, ro) = {
                    let g = &self.trusted[t].grants[g];
                    (g.mount.clone(), g.vol.clone(), g.readonly)
                };
                let name = [&b"vol-"[..], &vol].concat();
                if !may_pass_on(allow.as_deref(), &mount, &name, !ro) {
                    continue;
                }
                let want = if ro {
                    PROGRAM_READ
                } else {
                    rights::ALL & !rights::PUBLISH
                };
                let opened = match self.vol_conn(accts, parent.as_deref_mut(), &name, b"", want) {
                    Ok(f) => Some(f),
                    // a volume server with no room for the program's account is a refusal to start it, not a missing mount
                    Err(e) if shell_core::account_refusal_ends_start(e) => {
                        sys::handle_close(vmo);
                        close_all(&forward);
                        return Err(refused("an account on a volume", e));
                    }
                    Err(_) => None,
                };
                // a volume that is not there (no disk, or its server is down for good) is not a reason to refuse to run `ls`:
                // the program starts without that mount point and its own errors say what is missing
                if let Some(f) = opened {
                    if ns_push(
                        &mut startup,
                        &mut forward,
                        &mut mounts,
                        allow.as_deref(),
                        (&mount, &name),
                        f.ch,
                        !ro,
                    )
                    .is_err()
                    {
                        refuse_room!("a namespace entry", Status::NoMemory.code());
                    }
                }
            }
        }
        // the program's own spawn grant (OD118): a channel to this shell, kept with what the program holds so that what it
        // starts holds no more; absent below the depth limit, when the session turned the grant off, and for a program whose allowance is 1 (a spawn is a process
        // it would start: OD247, "1 keeps a program from ever starting another")
        self.pending_broker = None;
        // the program's own allowance (the profile's entry for it, else none) and no more than the program that asks for it has (OD118)
        let processes = proto::launch::allowance(
            trust.and_then(|t| self.trusted[t].processes),
            parent.as_ref().and_then(|p| p.processes),
        );
        if self.spawn_grant && processes != Some(1) {
            // (the broker's copy of the mounts is made before any handle is)
            let Some(held) = held_copy(&mounts) else {
                refuse_room!("the program's spawn grant", Status::NoMemory.code());
            };
            let c = sys::channel_create();
            if c.status != 0 {
                // (a program that is owed a spawn channel is not started without one)
                refuse_room!("the program's spawn channel", c.status);
            }
            let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
            if startup
                .push_role(Role::ServiceSpawn, forward.len() as u32)
                .is_err()
            {
                close_all(&[mine, theirs]);
                refuse_room!("the program's roles", Status::NoMemory.code());
            }
            forward.push(theirs);
            self.pending_broker = Some(Broker {
                pid: 0,
                root: 0,
                ch: mine,
                processes,
                accts: Accts::none(),
                cwd_path: cwd_path.clone(),
                mounts: held,
                confined: confined.clone(),
                tmp: chain_tmp.clone(),
                pending: None,
                job: Rc::new(Job::default()),
            });
        }
        // the program's PID (SGN6): the requester's own reservation, or one of the shell's, with a scope of its own for what `confine` runs (the
        // default confined namespace makes none). The connection is the program's `Role::Process`; the token goes to the launcher.
        let mut registration = match registration {
            Some(r) => r,
            None if self.pidd != 0 => {
                let new_scope = parent.is_none() && confined.is_some();
                let mut flags = if new_scope {
                    proto::pid::reserve::NEW_SCOPE
                } else {
                    0
                };
                // (a program of the shell's own: what the shell ignores for itself it does not)
                if parent.is_none() {
                    flags |= proto::pid::reserve::DEFAULTS;
                }
                // (D39: with a directory, the PID starts a chain: the process server then says when the last of it has ended,
                // a start that fails from here on included, and the directory is its to have removed)
                let reserved = match chain {
                    Some(n) => rt::pid::reserve_chain(self.pidd, flags, n),
                    None => rt::pid::reserve(self.pidd, flags),
                };
                match reserved {
                    Ok(r) => {
                        if chain.is_some() {
                            self.new_tmp = None;
                        }
                        r
                    }
                    Err(e) => refuse_room!("a PID", rt::pid::kernel_status(e)),
                }
            }
            None => refuse_room!(
                "a PID (there is no process server)",
                Status::NotSupported.code()
            ),
        };
        if startup
            .push_role(
                exec_of.map_or(Role::Process, |_| Role::ProcessExec),
                forward.len() as u32,
            )
            .is_err()
        {
            refuse_room!("the program's roles", Status::NoMemory.code());
        }
        // (the shell's own reservation: a requester's says 0, and its entry is the requester's to let go)
        let own_pid = registration.pid;
        // (before the program is made, so that a key typed from here on reaches it: what is sent to a reservation is kept)
        if parent.is_none() && self.job_control() && self.place(own_pid).is_err() {
            refuse_room!("a process group", Status::NoMemory.code());
        }
        forward.push(registration.take_conn());
        self.txid = self.txid.wrapping_add(1);
        let r = match exec_of {
            None => rt::launch::spawn_via(
                self.launch,
                vmo,
                offset,
                len,
                &startup,
                &forward,
                self.txid,
                processes.unwrap_or(0),
                registration.take_token(),
            ),
            // (the launcher binds nothing, so the program's `/proc` connection is tagged here; its job is its caller's)
            Some(p) => {
                let tagged = startup
                    .namespace
                    .iter()
                    .find(|(path, _)| path[..] == *b"/proc")
                    .and_then(|&(_, i)| forward.get(i as usize))
                    .map_or(0, |&h| rt::pid::tag(h, p));
                // (lent to the call, which gives it back; the shell is in it until then)
                let job = parent.as_deref().map(|b| b.job.clone()).unwrap_or_default();
                let own = job.0.take();
                if tagged != 0 || own == 0 {
                    job.0.set(own);
                    Err(Status::NoMemory.code())
                } else {
                    rt::launch::spawn_in_job(
                        self.launch,
                        vmo,
                        offset,
                        len,
                        &startup,
                        &forward,
                        self.txid,
                        processes.unwrap_or(0),
                        own,
                    )
                    .inspect(|l| {
                        job.0.set(l.job);
                    })
                    .map_err(|(e, back)| {
                        job.0.set(back);
                        e
                    })
                }
            }
        };
        sys::handle_close(vmo);
        match r {
            Ok(l) => {
                // (the program's job: kept in its broker, to pay for what the shell reads for it; a program with no spawn channel asks for nothing)
                match self.pending_broker.as_mut() {
                    // (an `exec`'s job is its caller's: the broker is given the caller's share of it once it is in the table)
                    Some(b) if exec_of.is_none() => b.job.0.set(l.job),
                    None if exec_of.is_none() => {
                        sys::handle_close(l.job);
                    }
                    _ => {}
                }
                Ok((l.proc, l.pid))
            }
            Err(e) => {
                if let Some(b) = self.pending_broker.take() {
                    b.close();
                }
                close_all(&forward);
                // (the launcher may have bound it before it failed: that entry is let go)
                if own_pid != 0 && self.pidd != 0 {
                    rt::pid::reap(self.pidd, own_pid, 0);
                    // (a reply there was no memory to take leaves it running: it is killed)
                    let _ = rt::pid::signal(self.pidd, own_pid, 9);
                }
                if e == proto::file::status::ABI_MISMATCH {
                    // (the requester's `posix_spawn` says ENOEXEC, AC1b)
                    return Err(HostError::Refused(
                        proto::file::status::ABI_MISMATCH,
                        String::from(ABI_MISMATCH_MSG),
                    ));
                }
                if e == Status::AccessDenied.code() {
                    // (DL4: the launcher refuses an image the shell may not run: the requester's EACCES)
                    return Err(HostError::Refused(e, String::from("permission denied")));
                }
                Err(refused("the launcher", e))
            }
        }
    }
}

impl Host for Os {
    fn stdin(&self) -> Stream {
        Stream(0)
    }
    fn stdout(&self) -> Stream {
        Stream(1)
    }
    fn stderr(&self) -> Stream {
        Stream(2)
    }

    fn spawn(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
        io: ProcIo,
    ) -> Result<Pid, HostError> {
        // programs read the terminal through the console server's line editor
        self.go_cooked();
        self.new_tmp = None;
        let started = self.start(argv, env, io);
        // (still the shell's only if the start failed before the process server had its chain)
        let tmp = self.new_tmp.take();
        let (h, id) = match started {
            Ok(x) => x,
            Err(e) => {
                if let (Some(n), Some(t)) = (tmp, self.tmp.as_mut()) {
                    remove_tree(t, &n, 0);
                }
                return Err(e);
            }
        };
        // (the program's end is watched once, so that what it started ends with it though nobody has waited for it; no room to watch: it is not started)
        if sys::port_bind_flags(
            self.port,
            h,
            signals::TERMINATED,
            KEY_PROC | u64::from(id),
            abi_oneshot(),
        )
        .status
            != 0
        {
            sys::process_kill(h, -1);
            let koid = sys::koids(h).a1 as u64;
            sys::handle_close(h);
            if self.pidd != 0 {
                rt::pid::reap(self.pidd, id, koid);
            }
            if let Some(b) = self.pending_broker.take() {
                b.close();
            }
            return Err(refused("watching the program", Status::NoMemory.code()));
        }
        self.procs.insert(id, h);
        self.cmdlines.insert(id, argv.join(" "));
        self.attach_broker(id, id);
        Ok(Pid(id))
    }

    fn wait(&mut self, pid: Pid) -> i32 {
        // (the pid stays in `procs` until the program is reaped: a program of its chain may still ask the shell to end it)
        if !self.procs.contains_key(&pid.0) {
            return -1;
        }
        let h = loop {
            self.serve();
            self.poll_ctl();
            if let Some(h) = self.ended(pid.0) {
                break h;
            }
            if self.fg_members.contains(&pid.0) && self.job_stopped() {
                if self.consuming == 0 {
                    self.keep_stopped_job();
                    return STOPPED_STATUS;
                }
                self.keep_going();
            }
            let Some(&now) = self.procs.get(&pid.0) else {
                return -1;
            };
            self.idle_on_job(now);
        };
        self.settle_pumps();
        self.procs.remove(&pid.0);
        self.forget_stop(pid.0);
        self.reap(pid.0, h)
    }

    fn try_wait(&mut self, pid: Pid) -> Option<i32> {
        self.serve();
        self.poll_ctl();
        let h = self.ended(pid.0)?;
        self.settle_pumps();
        self.procs.remove(&pid.0);
        self.forget_stop(pid.0);
        Some(self.reap(pid.0, h))
    }

    fn wait_any(&mut self, pids: &[Pid]) -> Option<(usize, i32)> {
        loop {
            for (i, p) in pids.iter().enumerate() {
                if !self.procs.contains_key(&p.0) {
                    return Some((i, -1));
                }
                if let Some(st) = self.try_wait(*p) {
                    return Some((i, st));
                }
            }
            self.poll_ctl();
            if self.take_interrupt() || self.hung {
                return None;
            }
            for p in pids {
                self.say_stopped(p.0);
            }
            // (every one of them, and what else the shell serves: an end, a stop, the terminal)
            let on: Vec<(u64, u32)> = pids
                .iter()
                .filter_map(|p| self.procs.get(&p.0))
                .map(|&h| (h, signals::TERMINATED))
                .collect();
            self.tell_jobs();
            self.idle(&on, u64::MAX);
        }
    }

    fn wait_timeout(&mut self, pid: Pid, ms: u64) -> WaitOutcome {
        if !self.procs.contains_key(&pid.0) {
            return WaitOutcome::Done(-1);
        }
        // (the user's own time; `u64::MAX` is no limit)
        let deadline = sys::clock_get().saturating_add(ms);
        loop {
            self.serve();
            self.poll_ctl();
            if self.take_interrupt() || self.hung {
                return WaitOutcome::Interrupted;
            }
            if !self.procs.contains_key(&pid.0) {
                return WaitOutcome::Done(-1);
            }
            if let Some(h) = self.ended(pid.0) {
                self.settle_pumps();
                self.procs.remove(&pid.0);
                self.forget_stop(pid.0);
                let code = self.reap(pid.0, h);
                return WaitOutcome::Done(code);
            }
            if sys::clock_get() >= deadline {
                return WaitOutcome::Timeout;
            }
            let Some(&h) = self.procs.get(&pid.0) else {
                continue;
            };
            // (one that the terminal has stopped is waited for all the same, and said so)
            self.say_stopped(pid.0);
            self.tell_jobs();
            self.idle(&[(h, signals::TERMINATED)], deadline);
        }
    }

    fn notices(&mut self) {
        // (before the prompt: a line typed once the prompt is out must not meet the console server's line editor, which would echo it
        // and then the shell again. A command that failed to start has left the terminal cooked)
        self.go_raw();
        if self.job_control() {
            self.serve();
            self.tell_jobs();
        }
    }

    fn job_disown(&mut self, id: Option<u32>) -> Result<(), String> {
        let at = match id {
            Some(i) => self.job_table.iter().position(|e| e.id == i),
            None => self.job_table.len().checked_sub(1),
        };
        let Some(at) = at else {
            return Err(match id {
                Some(i) => format!("{i}: no such job"),
                None => String::from("no jobs"),
            });
        };
        let pids = self.job_table.remove(at).pids;
        for &p in &pids {
            self.disowned.insert(p);
            self.reap_disowned(p);
        }
        Ok(())
    }

    fn pipe(&mut self) -> Result<(Stream, Stream), HostError> {
        let s = sys::socket_create();
        if s.status != 0 {
            return Err(HostError::Other(String::from("could not make a pipe")));
        }
        let (a, b) = (s.a1 as u64, s.a2 as u64);
        let w = dup(
            a,
            Rights::WRITE.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
        );
        let r = dup(
            b,
            Rights::READ.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
        );
        close_all(&[a, b]);
        let (Some(w), Some(r)) = (w, r) else {
            for h in [w, r].into_iter().flatten() {
                sys::handle_close(h);
            }
            return Err(HostError::Other(String::from("could not make a pipe")));
        };
        Ok((self.add_obj(Obj::PipeR(r)), self.add_obj(Obj::PipeW(w))))
    }

    fn read(&mut self, s: Stream, buf: &mut [u8]) -> Result<usize, HostError> {
        let h = match s.0 {
            0 => self.tty,
            _ => match self.objs.get_mut(&s.0) {
                Some(Obj::PipeR(h)) => *h,
                Some(Obj::FileR { data, pos }) => {
                    let n = buf.len().min(data.len() - *pos);
                    buf[..n].copy_from_slice(&data[*pos..*pos + n]);
                    *pos += n;
                    return Ok(n);
                }
                _ => return Err(HostError::Other(String::from("not readable"))),
            },
        };
        // the terminal: its news is heard meanwhile, and a hang-up is its end
        if s.0 == 0 {
            loop {
                let r = sys::socket_read(h, buf.as_mut_ptr(), buf.len());
                match r.status() {
                    Some(Status::Ok) => return Ok(r.a1),
                    Some(Status::ShouldWait) => {
                        self.poll_ctl();
                        // (a Ctrl-C ends the input, and the command then finds itself interrupted)
                        if self.hung || self.interrupt {
                            return Ok(0);
                        }
                        if !self.idle_input(h) {
                            return Err(no_memory());
                        }
                    }
                    Some(Status::PeerClosed) => return Ok(0),
                    _ => return Err(HostError::Other(String::from("read failed"))),
                }
            }
        }
        // a pipe: the shell keeps serving the programs that feed it while it waits for them
        loop {
            let r = sys::socket_read(h, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(Status::Ok) => return Ok(r.a1),
                Some(Status::ShouldWait) => {
                    self.keep_going();
                    if !self.serve_wait(h, signals::READABLE | signals::PEER_CLOSED) {
                        return Err(no_memory());
                    }
                }
                _ => return Ok(0), // the end of the stream
            }
        }
    }

    fn poll_read(
        &mut self,
        streams: &[Stream],
        buf: &mut [u8],
    ) -> Result<(usize, usize), HostError> {
        let handles: Vec<Option<u64>> = streams
            .iter()
            .map(|s| match self.objs.get(&s.0) {
                Some(Obj::PipeR(h)) => Some(*h),
                _ => None,
            })
            .collect();
        loop {
            for (i, h) in handles.iter().enumerate() {
                let Some(h) = h else { return Ok((i, 0)) };
                let r = sys::socket_read(*h, buf.as_mut_ptr(), buf.len());
                match r.status() {
                    Some(Status::Ok) => return Ok((i, r.a1)),
                    Some(Status::ShouldWait) => {}
                    _ => return Ok((i, 0)), // PEER_CLOSED: the end of that stream
                }
            }
            let mut bound = 0;
            let mut refused = false;
            for (i, h) in handles.iter().enumerate() {
                if let Some(h) = h {
                    if self.watch(
                        *h,
                        signals::READABLE | signals::PEER_CLOSED,
                        KEY_WAIT | i as u64,
                    ) {
                        bound = i + 1;
                    } else {
                        // (no room for the binding: an event that would end the wait may never come, so none is waited for)
                        refused = true;
                        break;
                    }
                }
            }
            if refused {
                for i in 0..bound {
                    self.unwatch(KEY_WAIT | i as u64);
                }
                return Err(no_memory());
            }
            self.keep_going();
            let stops = self.watch_stops();
            if stops.is_some() {
                self.pump(self.sleep_until(u64::MAX));
            }
            self.unwatch_stops(stops.unwrap_or(0));
            for i in 0..bound {
                self.unwatch(KEY_WAIT | i as u64);
            }
            if stops.is_none() {
                return Err(no_memory());
            }
        }
    }

    fn write(&mut self, s: Stream, bytes: &[u8]) -> Result<(), HostError> {
        let h = match s.0 {
            1 | 2 => self.tty,
            _ => match self.objs.get_mut(&s.0) {
                Some(Obj::PipeW(h)) => *h,
                Some(Obj::FileW { buf, .. }) => {
                    buf.extend_from_slice(bytes);
                    return Ok(());
                }
                _ => return Err(HostError::Other(String::from("not writable"))),
            },
        };
        if s.0 == 1 || s.0 == 2 {
            return io::write_all(h, bytes).map_err(|e| match e {
                io::IoError::PeerClosed => HostError::Closed,
                _ => HostError::Other(String::from("write failed")),
            });
        }
        let mut at = 0;
        while at < bytes.len() {
            let r = sys::socket_write(h, bytes[at..].as_ptr(), bytes.len() - at);
            match r.status() {
                Some(Status::Ok) => at += r.a1,
                Some(Status::ShouldWait) => {
                    self.keep_going();
                    if !self.serve_wait(h, signals::WRITABLE | signals::PEER_CLOSED) {
                        return Err(no_memory());
                    }
                }
                Some(Status::PeerClosed) => return Err(HostError::Closed),
                _ => return Err(HostError::Other(String::from("write failed"))),
            }
        }
        Ok(())
    }

    fn close(&mut self, s: Stream) {
        if s.0 < 3 {
            return;
        }
        match self.objs.remove(&s.0) {
            Some(Obj::PipeR(h) | Obj::PipeW(h)) => {
                sys::handle_close(h);
            }
            // (a file a program writes is stored when its pump ends, not here)
            Some(Obj::FileW {
                path,
                mut dir,
                buf,
                append,
                piped: false,
            }) => {
                core::mem::swap(&mut self.cwd_path, &mut dir);
                self.store_reporting(&path, &buf, append);
                core::mem::swap(&mut self.cwd_path, &mut dir);
            }
            _ => {}
        }
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Stream, HostError> {
        match mode {
            OpenMode::Read => {
                let data = self.read_file(path)?;
                Ok(self.add_obj(Obj::FileR { data, pos: 0 }))
            }
            // (checked at the open: the bytes are stored later, perhaps when the block has ended)
            OpenMode::Write | OpenMode::Append => {
                self.reached(path, true)?;
                Ok(self.add_obj(Obj::FileW {
                    path: String::from(path),
                    dir: self.cwd_path.clone(),
                    buf: Vec::new(),
                    append: matches!(mode, OpenMode::Append),
                    piped: false,
                }))
            }
        }
    }

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.reached(path, false)?;
        let rel = self.rel_path(path)?;
        // `/tmp/...` is the shell's own scratch directory (the parent of the programs' private ones), not part of the image
        let mut f = match rel.strip_prefix(b"tmp/") {
            Some(under) => match self.tmp.as_mut() {
                Some(t) => t.open(under, 0, rights::READ).map_err(host_err)?,
                None => return Err(HostError::NotFound),
            },
            None => self.root.open(&rel, 0, rights::READ).map_err(host_err)?,
        };
        let r = f.read_all();
        f.close();
        r.map(|v| v.to_vec()).map_err(host_err)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), HostError> {
        self.reached(path, true)?;
        self.store(path, bytes, false)
    }

    fn glob(&mut self, pattern: &str) -> Vec<String> {
        // Expand component by component: a component with `*`, `?` or `[` lists the directory reached so far and keeps the
        // entries that match (a name starting with `.` only when the pattern does); a plain component is appended as it is.
        let absolute = pattern.starts_with('/');
        let comps: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
        let mut paths: Vec<String> = alloc::vec![if absolute {
            String::from("/")
        } else {
            String::new()
        }];
        for (i, comp) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            let mut next: Vec<String> = Vec::new();
            for base in &paths {
                if !comp.contains(['*', '?', '[']) {
                    next.push(format!("{base}{comp}{}", if last { "" } else { "/" }));
                    continue;
                }
                let dir = if base.is_empty() {
                    String::from(".")
                } else {
                    base.clone()
                };
                let Ok(entries) = self.list_dir(&dir) else {
                    continue;
                };
                for (name, is_dir) in entries {
                    if name.starts_with('.') && !comp.starts_with('.') {
                        continue;
                    }
                    if !last && !is_dir {
                        continue;
                    }
                    if ish::builtins::glob_match(comp, &name) {
                        next.push(format!("{base}{name}{}", if last { "" } else { "/" }));
                    }
                }
            }
            paths = next;
        }
        // a pattern with no wildcard names itself: it matches only if it exists
        if !pattern.contains(['*', '?', '[']) {
            return Vec::new();
        }
        paths.retain(|p| !p.is_empty());
        paths.sort();
        paths
    }

    fn term_read(&mut self) -> TermIn {
        self.go_raw();
        if !self.inbuf.is_empty() {
            return TermIn::Bytes(core::mem::take(&mut self.inbuf));
        }
        if self.hung {
            return TermIn::Gone;
        }
        // an interrupt that came with typed bytes: if the command those bytes made did not take it (`interrupted`, a wait), it is
        // for the line being edited
        if core::mem::take(&mut self.late_interrupt) && core::mem::take(&mut self.interrupt) {
            return TermIn::Interrupt;
        }
        loop {
            // the terminal's news first: an interrupt is not typed text. (At the prompt the escape key is nothing: the shell's group is
            // never its target, and there is no job.)
            let news = self.owner_news();
            if self.hung || news & ctl::owner::HANGUP != 0 {
                self.hung = true;
                return TermIn::Gone;
            }
            if news & ctl::owner::INTERRUPT != 0 {
                // what was typed before the Ctrl-C comes first (the news travels apart from the bytes the console server wrote
                // to the terminal socket ahead of it)
                self.read_ahead();
                if self.inbuf.is_empty() {
                    // (the editor shows it)
                    self.unechoed = false;
                    return TermIn::Interrupt;
                }
                // (`interrupt` is what a command that runs now sees, so a Ctrl-C typed with the command still ends it)
                self.interrupt = true;
                self.late_interrupt = true;
                return TermIn::Bytes(core::mem::take(&mut self.inbuf));
            }
            let mut buf = [0u8; 256];
            let r = sys::socket_read(self.tty, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(Status::Ok) if r.a1 > 0 => return TermIn::Bytes(buf[..r.a1].to_vec()),
                Some(Status::Ok) | Some(Status::ShouldWait) => {}
                _ => return TermIn::Gone,
            }
            if !self.watch(
                self.tty,
                signals::READABLE | signals::PEER_CLOSED,
                KEY_WAIT | 1,
            ) {
                return TermIn::Gone;
            }
            // (a background job may ask for a program, or write a redirected file, while the shell waits for a key: they are on the
            // port too, as is the terminal's news, and served as they come)
            let w = self.pump(self.sleep_until(u64::MAX));
            self.unwatch(KEY_WAIT | 1);
            if w != 0 && w != Status::TimedOut.code() {
                return TermIn::Gone;
            }
        }
    }

    fn list_dir(&mut self, path: &str) -> Result<Vec<(String, bool)>, HostError> {
        self.reached(path, false)?;
        let rel = self.rel_path(path)?;
        let want = rights::READ | rights::ENUMERATE;
        // (`/tmp` is the shell's own scratch directory, as for `read_file`: the programs' private ones are its entries)
        let under = match rel.strip_prefix(b"tmp") {
            Some(b"") => Some(&b""[..]),
            Some(rest) => rest.strip_prefix(b"/"),
            None => None,
        };
        let (dir, rel) = match under {
            Some(u) => (self.tmp.as_mut().ok_or(HostError::NotFound)?, u),
            None => (&mut self.root, &rel[..]),
        };
        let mut d = if rel.is_empty() {
            dir.clone_conn(want)
        } else {
            dir.open(rel, flags::DIRECTORY, want)
        }
        .map_err(host_err)?;
        let list = d.read_dir();
        d.close();
        let list = list.map_err(host_err)?;
        Ok(list
            .into_iter()
            .map(|e| (String::from_utf8_lossy(&e.name).into_owned(), e.is_dir))
            .collect())
    }

    fn interrupted(&mut self) -> bool {
        self.poll_ctl();
        self.take_interrupt()
    }

    fn pipeline(&mut self, foreground: bool) {
        if self.job_control() {
            self.settle_terminal();
            self.stage_fg = foreground;
            self.stage_group = if foreground { self.fg_group } else { 0 };
            (self.starting, self.early_int) = (foreground, None);
            self.early_keys = EarlyKeys::default();
        }
    }

    fn started(&mut self, _pids: &[Pid]) -> bool {
        if !self.job_control() {
            return true;
        }
        // A Ctrl-C from before the job had the terminal reached the shell alone: the group gets it now that all of it is there.
        self.poll_ctl();
        self.starting = false;
        let typed = self.early_int.take();
        let keys = core::mem::take(&mut self.early_keys);
        let all = self.interrupt;
        // (the hang-up came while it was being started: the terminal's SIGHUP may have found the shell's group only)
        if self.hung {
            self.signal_job(self.fg_group, &self.fg_members.clone(), 1);
            self.signal_job(self.fg_group, &self.fg_members.clone(), 18);
            self.interrupt = false;
        } else if all {
            self.interrupt = false;
            if self.fg_group != 0 {
                rt::pid::kill(self.pidd, -(self.fg_group as i32), 2).ok();
            }
        } else if let Some(from) = typed {
            for &p in self.fg_members.iter().skip(from) {
                rt::pid::kill(self.pidd, p as i32, 2).ok();
            }
        }
        // (those placed after another key was typed: the group's signal had come and gone, and the job would never be all stopped, or
        // part of it would outlive the key. One placed just before the key was heard may get it twice, as with Ctrl-C)
        let mut stopped = false;
        for (p, sig) in keys.resend(&self.fg_members, self.hung) {
            rt::pid::kill(self.pidd, p as i32, sig).ok();
            stopped |= EarlyKeys::stops(sig);
        }
        // (a hang-up meanwhile: `consoled` tells the shell before it has `pidd` signal the group, so one the shell has not heard of by
        // now continues what was just stopped. One it has heard of may have come first, and the job is continued again)
        if stopped {
            self.poll_ctl();
            if self.hung {
                self.signal_job(self.fg_group, &self.fg_members.clone(), 18);
            }
        }
        // (once, whichever way it was heard: only one that nobody has shown)
        if core::mem::take(&mut self.unechoed) && !self.hung && (all || typed.is_some()) {
            self.say(b"^C\r\n");
        }
        true
    }

    fn consuming(&mut self, on: bool) {
        self.consuming = if on {
            self.consuming + 1
        } else {
            self.consuming.saturating_sub(1)
        };
    }

    fn job_list(&mut self) -> Vec<JobLine> {
        self.serve();
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for e in core::mem::take(&mut self.job_table) {
            let name = self.job_name(&e.pids);
            if !e.running {
                out.push(JobLine {
                    id: e.id,
                    run: JobRun::Stopped,
                    name,
                });
                keep.push(e);
                continue;
            }
            // a job in the background: done once every program of it has ended (then reaped and forgotten)
            let ended = e
                .pids
                .iter()
                .all(|&p| !self.procs.contains_key(&p) || self.ended(p).is_some());
            if ended {
                let status = self.reap_job(&e.pids);
                out.push(JobLine {
                    id: e.id,
                    run: JobRun::Done(status),
                    name,
                });
            } else {
                out.push(JobLine {
                    id: e.id,
                    run: JobRun::Running,
                    name,
                });
                keep.push(e);
            }
        }
        self.job_table = keep;
        out
    }

    fn job_continue(
        &mut self,
        id: Option<u32>,
        foreground: bool,
    ) -> Result<Vec<(Pid, String)>, String> {
        let at = match id {
            Some(i) => self.job_table.iter().position(|e| e.id == i),
            None => self
                .job_table
                .iter()
                .rposition(|e| !foreground || !e.running)
                .or_else(|| self.job_table.len().checked_sub(1)),
        };
        let Some(at) = at else {
            return Err(match id {
                Some(i) => format!("{i}: no such job"),
                None => String::from("no jobs"),
            });
        };
        if !foreground && self.job_table[at].running {
            return Err(format!("{}: already running", self.job_table[at].id));
        }
        let (mut pgrp, pids) = (self.job_table[at].pgrp, self.job_table[at].pids.clone());
        let stages: Vec<(Pid, String)> = pids
            .iter()
            .map(|p| (Pid(*p), self.cmdlines.get(p).cloned().unwrap_or_default()))
            .collect();
        (self.starting, self.early_int, self.unechoed) = (false, None, false);
        self.early_keys = EarlyKeys::default();
        if foreground {
            // the terminal is the job's again. The group it was filed under may hold none of it any more (its first stage ended, and
            // the rest took groups of their own): then it is one that a running program of the job is in
            let mut groups = Vec::new();
            for &p in &pids {
                if self.runs(p) {
                    groups.extend(rt::pid::getpg(self.pidd, p).ok().map(|g| g.0));
                }
            }
            if !groups.contains(&pgrp) {
                // (0: all of it has ended, and it is only waited for)
                pgrp = groups.first().copied().unwrap_or(0);
            }
            if pgrp != 0 && rt::pid::tcsetpgrp(self.pidd, pgrp, false).is_err() {
                return Err(format!(
                    "{}: cannot be given the terminal",
                    self.job_table[at].id
                ));
            }
            let e = self.job_table.remove(at);
            self.resumed_job = Some(e.id);
            self.fg_group = pgrp;
            if pgrp != 0 {
                self.fg_members.clone_from(&e.pids);
            }
            self.go_cooked();
            // (in the mode it left it)
            if let Some(m) = e.mode {
                self.control(Control::SetMode(m), &[]);
            }
            let name = self.job_name(&e.pids);
            self.say(format!("{name}\r\n").as_bytes());
            self.signal_job(pgrp, &pids, 18);
        } else {
            self.signal_job(pgrp, &pids, 18);
            self.job_table[at].running = true;
            // (a stop that follows is told again, even if the server says only the stop)
            self.job_table[at].told = false;
            let name = self.job_name(&self.job_table[at].pids);
            let id = self.job_table[at].id;
            self.say(format!("[{id}]+  {name} &\r\n").as_bytes());
        }
        Ok(stages)
    }

    fn finished(&mut self) {
        self.resumed_job = None;
        (self.starting, self.early_int, self.unechoed) = (false, None, false);
        self.early_keys = EarlyKeys::default();
        self.settle_terminal();
        // (a Ctrl-C that reached the job is not the next command's)
        self.owner_news();
        self.interrupt = self.hung && !self.hung_said;
        self.go_raw();
        self.drop_lone_eof();
    }

    fn kill_job(&mut self, pids: &[Pid]) {
        // (what the job's programs started is in its group and ends with it, J6. The group is the one the job was given, not the one a
        // program is in now: it may have moved itself into another job's)
        for p in pids {
            if let Some(group) = self.job_groups.remove(&p.0) {
                // (never 0: that is the shell's own)
                if group != 0 {
                    rt::pid::kill(self.pidd, -(group as i32), 9).ok();
                }
            }
        }
        for &p in pids {
            self.kill(p);
        }
    }

    fn kill(&mut self, pid: Pid) {
        if let Some(&h) = self.procs.get(&pid.0) {
            sys::process_kill(h, -1);
            if self.execs.contains_key(&pid.0) {
                rt::pid::kill(self.pidd, pid.0 as i32, 9).ok();
            }
        }
    }

    fn halt(&mut self) {
        self.settle_pumps();
        // ask init to end the session, then wait to be stopped
        if sys::channel_write(self.init_ch, b"halt".as_ptr(), 4, core::ptr::null(), 0).status == 0 {
            // (the session is stopped, this shell with it, or whoever was asked lets go of the channel)
            sys::object_wait(self.init_ch, signals::PEER_CLOSED, u64::MAX);
        }
    }

    fn table(&self) -> Vec<(String, String)> {
        let dot = if self.cwd_writable && self.reach(&self.cwd_path) == Some(true) {
            "rw"
        } else {
            "r"
        };
        let always = |v: &mut Vec<(String, String)>| {
            v.push((String::from("."), String::from(dot)));
            if self.dev.is_some() {
                v.push((String::from("/dev"), String::from("rw")));
            }
            if self.tmp.is_some() {
                v.push((String::from("/tmp"), String::from("rw")));
            }
            // (the session's directory for what programs bind, or the program's own: SKT6)
            if self.full_root.is_some() {
                v.push((String::from("/run"), String::from("rw")));
            }
            if self.proc_root.is_some() {
                v.push((String::from("/proc"), String::from("r")));
            }
        };
        match self.confined.last() {
            Some(g) => {
                // (a grant of `.` is the entry `always` makes, at the rights every block leaves it)
                let mut v: Vec<(String, String)> =
                    g.iter().filter(|(p, _)| p != ".").cloned().collect();
                always(&mut v);
                v
            }
            None => {
                let mut v = alloc::vec![(String::from("/"), String::from("r"))];
                always(&mut v);
                if self.registry.is_some() {
                    v.push((String::from("/svc"), String::from("r")));
                }
                v
            }
        }
    }

    fn confine(&mut self, grants: &[(String, String)]) -> Result<(), HostError> {
        let now = self.table();
        let cwd_writable = self.cwd_writable && self.reach(&self.cwd_path) == Some(true);
        let mut kept: Vec<(String, String)> = Vec::new();
        for (path, rw) in grants {
            let Some(abs) =
                shell_core::grant_path(path.as_bytes(), &self.cwd_path).map_err(|_| no_memory())?
            else {
                return Err(HostError::Other(format!(
                    "{path}: a grant is an absolute path or `.`"
                )));
            };
            let abs = String::from_utf8_lossy(&abs).into_owned();
            // a grant must lie inside the table the shell has now, with no more rights (SHELL-SPEC SHI2); volumes come
            // from the registry connection, and outside every block any of them may be named. The working directory, named
            // either way, has its own rights (OD495)
            let is_volume = abs.starts_with("/mnt/") && self.registry.is_some();
            // (inside a block only a volume grant of it covers a volume: an entry `/` or `/mnt` is of the memory filesystem, where
            // `/mnt` holds no volume)
            // (inside a block, what its blocks reach: the table's `/tmp` and `/run` are each program's own and cover nothing)
            let inside = if !self.confined.is_empty() {
                let at = if abs == "." {
                    &self.cwd_path[..]
                } else {
                    abs.as_bytes()
                };
                self.reach(at).is_some_and(|w| w || rw == "r")
            } else {
                is_volume
                    || now.iter().any(|(e, r)| {
                        (e == "/"
                            || abs == *e
                            || abs
                                .strip_prefix(e.as_str())
                                .is_some_and(|x| x.starts_with('/')))
                            && (r == "rw" || rw == "r")
                    })
            };
            let covered = if abs == "." {
                rw == "r" || cwd_writable
            } else if shell_core::names_cwd(abs.as_bytes(), &self.cwd_path) {
                inside && (rw == "r" || cwd_writable)
            } else {
                // (no other directory of the memory filesystem is granted writable: the table's `/tmp` is each program's own, and
                // would let an inner block name what an outer one left read-only)
                inside && (rw == "r" || is_volume)
            };
            if !covered {
                return Err(HostError::Denied);
            }
            // and it must exist, now: an error at `confine`, not later in a program. (The shell's own root is read-only, and whether
            // the working directory may be written is known already; a volume says what it allows)
            let at = if abs == "." {
                String::from_utf8_lossy(&self.cwd_path).into_owned()
            } else {
                abs.clone()
            };
            let f = self.open_grant(&at, if is_volume { rw } else { "r" })?;
            f.close();
            kept.push((abs, rw.clone()));
        }
        self.last_block += 1;
        self.entered.push((self.last_block, self.cwd_path.clone()));
        self.confined.push(kept);
        Ok(())
    }

    fn unconfine(&mut self) {
        self.confined.pop();
        // (a `cd` made in the block ends with it. Should the directory be gone, the shell stays where it is, which the blocks
        // still in force reach)
        if let Some((_, entry)) = self.entered.pop() {
            if entry != self.cwd_path {
                let entry = String::from_utf8_lossy(&entry);
                if self.chdir(&entry).is_err() {
                    self.say(format!("sh: confine: could not return to {entry}\r\n").as_bytes());
                }
            }
        }
    }

    fn block(&self) -> u64 {
        self.entered.last().map_or(0, |(n, _)| *n)
    }

    fn in_force(&self, block: u64) -> bool {
        block == 0 || self.entered.iter().any(|(n, _)| *n == block)
    }

    fn environ(&self) -> Vec<(String, String)> {
        // the identity the session gives
        let mut v: Vec<(String, String)> = self.session_env.clone();
        v.sort();
        v
    }

    fn cwd(&self) -> String {
        String::from_utf8_lossy(&self.cwd_path).into_owned()
    }

    fn chdir(&mut self, path: &str) -> Result<(), HostError> {
        let abs = shell_core::resolve(&self.cwd_path, path.as_bytes()).map_err(|_| no_memory())?;
        if self.reach(&abs).is_none() {
            return Err(HostError::NotFound);
        }
        let rel: &[u8] = &abs[1..]; // without the leading slash
        let want = PROGRAM_READ;
        let root = &mut self.root;
        let opened = with_execute(want, |w| {
            if rel.is_empty() {
                Ok(root.clone_conn(w)?)
            } else {
                Ok(root.open(rel, flags::DIRECTORY, w)?)
            }
        });
        match opened {
            Ok(d) => {
                let old = core::mem::replace(&mut self.cwd, d);
                old.close();
                self.cwd_path = abs.to_vec();
                self.cwd_writable = self.may_write(&abs[1..]);
                Ok(())
            }
            Err(e) if e == proto::file::status::NOT_DIRECTORY => {
                Err(HostError::Other(String::from("not a directory")))
            }
            Err(_) => Err(HostError::NotFound),
        }
    }
}

impl Os {
    /// A connection for a `confine` grant: a path under `/mnt/<volume>` is that volume (from the registry), anything else a
    /// directory of the shell's own root, with the rights asked for (what may be written is what the table the grant is checked against
    /// says, and a read-only node refuses every write).
    fn open_grant(&mut self, path: &str, rw: &str) -> Result<Fs, HostError> {
        self.open_grant_in(&mut Accts::none(), None, path, rw)
    }

    /// `open_grant` for a program being started: the connection is in the program's account on its server.
    fn open_grant_in(
        &mut self,
        accts: &mut Accts,
        parent: Option<&mut Broker>,
        path: &str,
        rw: &str,
    ) -> Result<Fs, HostError> {
        let want = if rw == "rw" {
            rights::ALL & !rights::PUBLISH
        } else {
            PROGRAM_READ
        };
        let abs = shell_core::resolve(b"/", path.as_bytes()).map_err(|_| no_memory())?;
        let rel: &[u8] = &abs[1..];
        let map = |e: i32| match e {
            e if e == proto::file::status::NOT_FOUND => HostError::NotFound,
            e if e == Status::AccessDenied.code() => HostError::Denied,
            e if shell_core::out_of_room(e) => refused("a grant", e),
            e => HostError::Other(format!("error {e}")),
        };
        if let Some(rest) = rel.strip_prefix(b"mnt/") {
            let (vol, sub) = match rest.iter().position(|&b| b == b'/') {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &b""[..]),
            };
            let name = [&b"vol-"[..], vol].concat();
            return self.vol_conn(accts, parent, &name, sub, want).map_err(map);
        }
        self.mem_conn(accts, rel, want).map_err(map)
    }

    /// Write a file (create or truncate; or append).
    fn store(&mut self, path: &str, bytes: &[u8], append: bool) -> Result<(), HostError> {
        let rel = self.rel_path(path)?;
        // (`>>`: the stream a server that stores by stream sends has APPEND from the open, so the end is found by the write that lands there, in one call; a server that
        // sends none is asked for the length and written to)
        let fl = if append {
            flags::CREATE | flags::APPEND
        } else {
            flags::CREATE | flags::TRUNCATE
        };
        // (OD495: wherever the file system lets it be written, as for a program. `/tmp` is written through the shell's own connection, in
        // its own account; the rest through the one the programs' connections are made from. The server refuses a read-only place)
        let (dir, under) = match rel.strip_prefix(b"tmp/") {
            Some(under) => (self.tmp.as_mut(), under),
            None => (self.full_root.as_mut(), &rel[..]),
        };
        let Some(dir) = dir else {
            return Err(HostError::Denied);
        };
        let mut f = dir.open(under, fl, rights::WRITE).map_err(|e| {
            if e.status() == Status::AccessDenied.code() {
                HostError::Denied
            } else {
                host_err(e)
            }
        })?;
        // (a stream with APPEND ignores the offset)
        let r = if append && f.stream == 0 {
            // (no stream: the end is the server's size now)
            f.size().and_then(|end| f.write_all(end, bytes))
        } else {
            f.write_all(0, bytes)
        };
        f.close();
        r.map_err(host_err)
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    // without a console server the shell is not on a terminal: it reads a script from standard input (the Tty role's
    // stream) and prints no prompt
    let (Some(tty), Some(root_ch), Some(launch)) = (
        env.handle(Role::Tty),
        env.handle(Role::ServiceFs),
        env.handle(Role::ServiceLaunch),
    ) else {
        return 3;
    };
    let ctl_ch = env.handle(Role::ServiceConsole);
    let init_ch = env.handle(Role::ServiceInit);
    // the shell's one port, for its whole life (QDEF1)
    let port = sys::port_create();
    if port.status != 0 {
        return 5;
    }
    let port = port.a1 as u64;
    let mut root = Fs::new(root_ch);
    let Ok(cwd) = with_execute(PROGRAM_READ, |w| {
        Ok(root.open(b"home", flags::DIRECTORY, w)?)
    }) else {
        return 4;
    };
    // the process server: the shell waits for its programs' ends by their handles; an interactive one is
    // not ended by what is sent to its group (Ctrl-C's signals are its jobs' to take)
    let pidd = env.handle(Role::Process).unwrap_or(0);
    let mut own_pid = 0;
    if pidd != 0 {
        // (an interactive shell is told of its programs' stops and goings on; a script's waits on their handles alone)
        let hello = if ctl_ch.is_some() {
            rt::pid::hello(pidd)
        } else {
            rt::pid::hello_no_events(pidd)
        };
        let Ok(me) = hello else {
            return 6;
        };
        own_pid = me.pid;
        if ctl_ch.is_some() {
            // (SIGHUP too: the shell is told of a hang-up and ends when its foreground job has)
            let ignored = [1u32, 2, 3, 15, 20, 21, 22]
                .iter()
                .fold(0u64, |m, s| m | 1 << (s - 1));
            rt::pid::sets(pidd, 0, ignored, 0).ok();
        }
        if sys::port_bind(port, pidd, signals::READABLE | proto::pid::ASK, KEY_SIG).status != 0 {
            return 5;
        }
    }
    // (the terminal's news and events, for the shell's whole life)
    if let Some(ctl) = ctl_ch {
        let mask = signals::READABLE | signals::PEER_CLOSED | ctl::owner::ALL;
        if sys::port_bind(port, ctl, mask, KEY_CTL).status != 0 {
            return 5;
        }
    }
    let os = Os {
        port,
        pumps_out: BTreeMap::new(),
        pumps_in: BTreeMap::new(),
        next_pump: 0,
        broker_buf: Vec::new(),
        tty,
        root,
        cwd,
        cwd_path: b"/home".to_vec(),
        cwd_writable: false,
        full_root: env.handle(Role::FsRoot).map(Fs::new),
        launch,
        ctl: ctl_ch.unwrap_or(u64::MAX),
        init_ch: init_ch.unwrap_or(u64::MAX),
        trusted: Vec::new(),
        quota: None,
        registry: env.handle(Role::ServiceRegistry).map(Fs::new),
        tmp: env.handle(Role::TmpDir).map(Fs::new),
        dev: env.handle(Role::DevDir).map(Fs::new),
        proc_root: env.handle(Role::ProcDir).map(Fs::new),
        pidd,
        asked: rt::pid::Asked::new(),
        jobs: 0,
        new_tmp: None,
        txid: 0,
        inbuf: Vec::new(),
        objs: BTreeMap::new(),
        next_stream: 3,
        procs: BTreeMap::new(),
        cmdlines: BTreeMap::new(),
        job_table: Vec::new(),
        next_job: 1,
        resumed_job: None,
        session_env: Vec::new(),
        confined: Vec::new(),
        entered: Vec::new(),
        last_block: 0,
        raw: false,
        interrupt: false,
        late_interrupt: false,
        interactive: ctl_ch.is_some(),
        pid: own_pid,
        fg_group: 0,
        fg_members: Vec::new(),
        stage_group: 0,
        stage_fg: false,
        early_int: None,
        early_keys: EarlyKeys::default(),
        unechoed: false,
        starting: false,
        consuming: 0,
        hung: false,
        hung_said: false,
        news: 0,
        stops: BTreeMap::new(),
        job_news: Vec::new(),
        disowned: alloc::collections::BTreeSet::new(),
        said_stopped: alloc::collections::BTreeSet::new(),
        ctl_gone: false,
        spawn_grant: true,
        chains: shell_core::chains::Chains::new(),
        pending_broker: None,
        execs: BTreeMap::new(),
        job_groups: BTreeMap::new(),
        exec_ids: BTreeMap::new(),
        next_exec: proto::pid::PID_LIMIT,
    };
    let mut os = os;
    os.cwd_writable = os.may_write(b"home");
    let profile_loaded = env
        .var(b"PROFILE")
        .and_then(|b| core::str::from_utf8(b).ok())
        .is_some_and(|t| os.load_profile(t));
    if !profile_loaded {
        os.load_trusted();
    }
    // (after the profile: the shell's `$env` starts from the identity it gives)
    let mut sh = ish::Shell::new(os);
    sh.name = String::from("sh");
    if !sh.host.interactive {
        // not on a terminal: the standard messages, no prompt, no echo
        let code = ish::repl::run_batch(&mut sh);
        sh.host.settle_pumps();
        return code;
    }
    sh.legacy = true;
    sh.help = String::from(HELP);
    // (the terminal goes raw **before** the banner and the first prompt: a byte typed once the prompt is out would otherwise reach the console server's line editor, which echoes
    // it, and the switch to raw mode discards what that editor holds: the first characters of the first command were lost, `sh: o: not found` for `echo release`)
    sh.host.go_raw();
    sh.host.say(BANNER);
    let code = ish::repl::run_interactive(&mut sh);
    sh.host.settle_pumps();
    code
}
