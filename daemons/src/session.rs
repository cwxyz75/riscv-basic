//! The session manager's code (UV5, UV5a, UV7; T128): profiles, the stack of services one session is made of, the login
//! prompts and the boot policy. It is compiled into `sessiond` (which runs it in production) and into `initdemo` (whose test aids
//! build sessions themselves). Nothing here uses authority only `init` has: what it needs from
//! the kernel's first process comes in as [`Powers`].
//!
//! **Allocations** (FA9, OD422): nothing here allocates infallibly. Start-up (the profiles and `authd`) turns a refusal into `or_abort`; a **login**
//! (`start_stack`) refused for room fails that login, with a message on the console, and the manager stays up for the next. What a start had made
//! is taken down ([`Build`]'s drop: the session's job is killed and every handle not handed on is closed). It is not tried again by itself
//! (CONCURRENCY rule 4): a login is asked for again at the prompt, or, for an autologin, by Enter.
#![allow(dead_code)]

use falloc::{try_format, FString, FVec, NoMemory, OrAbort};
use proto::startup::Role;
use rt::io;
use supervise::console::{LineReader, ReadEnd, Serial};

/// A named entry of the boot image.
pub fn image_entry<'a>(
    img: &'a [u8],
    entries: &[proto::bootimg::Entry],
    name: &[u8],
) -> Option<&'a [u8]> {
    let e = entries.iter().find(|e| e.name == name)?;
    img.get(e.offset as usize..(e.offset + e.size) as usize)
}

/// A program of the boot image where it lies in the image's VMO `image_vmo`. A program is started from this, never from bytes read into memory:
/// from the sealed image its text and plain read-only data are mapped, one copy for every process that runs it (DL4).
fn image_program(
    image_vmo: u64,
    entries: &[proto::bootimg::Entry],
    name: &[u8],
) -> Option<rt::spawn::ImageRef> {
    let e = entries.iter().find(|e| e.name == name)?;
    Some(rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    })
}

/// Bytes shown as text, with U+FFFD for what is not UTF-8: a `Display`, so that a message takes no room of its own.
pub struct Lossy<'a>(pub &'a [u8]);

impl core::fmt::Display for Lossy<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for c in self.0.utf8_chunks() {
            f.write_str(c.valid())?;
            if !c.invalid().is_empty() {
                f.write_str("\u{fffd}")?;
            }
        }
        Ok(())
    }
}

/// `bytes` as text ([`Lossy`]), in room that may be refused.
pub fn lossy(bytes: &[u8]) -> Result<FString, NoMemory> {
    let mut s = FString::new();
    s.try_reserve(bytes.len())?;
    try_format!(&mut s, "{}", Lossy(bytes))?;
    Ok(s)
}

/// A profile as read from the image, with its text (the shell is given it to read its own grants).
pub struct Loaded {
    pub profile: profile::Profile,
    pub text: FString,
}

/// Every profile in the boot image's `etc/profiles/` (a profile that does not parse is skipped, and said so). **Start-up**: a refusal aborts.
pub fn load_profiles(img: &[u8], entries: &[proto::bootimg::Entry]) -> FVec<Loaded> {
    let mut out = FVec::new();
    for e in entries
        .iter()
        .filter(|e| e.name.starts_with(b"etc/profiles/") && e.name.ends_with(b".json"))
    {
        let Some(bytes) = image_entry(img, entries, e.name) else {
            continue;
        };
        let text = lossy(bytes).or_abort("a profile's text");
        match profile::Profile::parse(&text) {
            Ok(p) => out
                .try_push(Loaded { profile: p, text })
                .or_abort("the profiles"),
            Err(profile::ProfileError::NoMemory) => Err(NoMemory).or_abort("a profile"),
            Err(err) => rt::println!("sessiond: {}: {err}", Lossy(e.name)),
        }
    }
    out
}

/// Where a session's terminal comes from: the serial line (through a console server), or a socket the caller holds (no
/// console server: the shell runs a script from it, and the session has no volumes).
#[derive(Clone, Copy)]
pub enum Term {
    Serial(u64),
    /// A byte socket a backend provider holds the other end of (UV7): the console server serves it, treats its closing as a
    /// detach and takes a new one on the stack's `term` channel.
    Backend(u64),
    Socket(u64),
}

/// The most services of a session besides the four the supervisor watches.
const OTHERS: usize = 8;

/// The services of one interactive session, in start order.
pub struct Stack {
    /// The job every process of the session lives in (handle with every right): `stop_stack` ends
    /// whatever is left in it, and its limits are the whole session's.
    pub session: u64,
    pub memfsd: u64,
    pub launcher: u64,
    pub consoled: Option<u64>,
    pub sh: u64,
    /// `sh` writes here when the user says `halt`.
    pub halt: Option<u64>,
    /// A connection to the service registry, to ask the volumes to commit before the session ends.
    pub registry: Option<rt::fs::Fs>,
    /// Init's end of the console server's attach channel (a `Term::Backend` session): `proto::console::term`.
    pub term: Option<u64>,
    /// The processes of the services nothing waits on (`devd`, `procd`, the volume services): kept, since closing the last handle of a process
    /// ends it, and closed with the session (0: none).
    pub others: [u64; OTHERS],
}

/// Why a session did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// Refused for room (memory, a quota): this login fails, the manager goes on.
    Memory,
    /// A service of the session ended while it was starting: as a service that dies in a session.
    Ended,
    /// Anything else (the exit code of the manager).
    Code(i32),
}

impl From<NoMemory> for StartError {
    fn from(_: NoMemory) -> StartError {
        StartError::Memory
    }
}

/// Is `status` a refusal for room?
fn room(status: i32) -> bool {
    use rt::abi::status::Status;
    status == Status::NoMemory.code()
        || status == Status::Quota.code()
        || status == proto::file::status::QUOTA
}

fn refused(status: i32, code: i32) -> StartError {
    if room(status) {
        StartError::Memory
    } else {
        StartError::Code(code)
    }
}

/// A kernel call's handle, or why the start fails.
fn made(r: rt::Ret, code: i32) -> Result<u64, StartError> {
    if r.status != 0 {
        return Err(refused(r.status, code));
    }
    Ok(r.a1 as u64)
}

fn spawn_failed(e: rt::spawn::SpawnError) -> StartError {
    use rt::spawn::SpawnError as E;
    match e {
        E::Sys(s) if room(s) => StartError::Memory,
        E::ProcessLimit => StartError::Memory,
        _ => StartError::Code(33),
    }
}

fn fs_failed(e: rt::fs::FsError) -> StartError {
    if e.status() == rt::abi::status::Status::PeerClosed.code() {
        StartError::Ended
    } else {
        refused(e.status(), 35)
    }
}

/// A best-effort part of a session: refused for room, the login fails; failing otherwise, the session goes without it.
fn optional<T>(r: Result<T, StartError>) -> Result<Option<T>, StartError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(StartError::Memory) => Err(StartError::Memory),
        Err(_) => Ok(None),
    }
}

/// A best-effort part that has nothing to say (the service is not there, or did not answer).
const WITHOUT: StartError = StartError::Ended;

/// The most handles a start holds at once.
const HELD: usize = 48;

/// What a start has made and not yet handed on. Its drop closes every handle still here and, unless the start succeeded, first ends the session's job
/// (and with it every process started in it): a start that is refused leaves nothing behind.
struct Build {
    session: u64,
    held: [u64; HELD],
    n: usize,
    done: bool,
}

impl Build {
    fn new(session: u64) -> Build {
        Build {
            session,
            held: [0; HELD],
            n: 0,
            done: false,
        }
    }

    /// Keep `h` until it is handed on or closed.
    fn hold(&mut self, h: u64) -> u64 {
        match self.held.get_mut(self.n) {
            Some(slot) => {
                *slot = h;
                self.n += 1;
            }
            // INVARIANT: a start makes fewer than `HELD` handles that live at once (each is counted where it is made)
            None => debug_assert!(false, "a start holds more handles than HELD"),
        }
        h
    }

    /// `h` is someone else's now (a startup message or a channel message took it).
    fn give(&mut self, h: u64) {
        if let Some(i) = self.held[..self.n].iter().position(|&x| x == h) {
            self.n -= 1;
            self.held[i] = self.held[self.n];
        }
    }

    fn close(&mut self, h: u64) {
        self.give(h);
        rt::sys::handle_close(h);
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        if !self.done {
            rt::sys::job_kill(self.session, -1);
        }
        for &h in &self.held[..self.n] {
            rt::sys::handle_close(h);
        }
        if !self.done {
            rt::sys::handle_close(self.session);
        }
    }
}

/// What every service of a session is started with.
struct Services<'a> {
    image_vmo: u64,
    entries: &'a [proto::bootimg::Entry<'a>],
    session: u64,
    memfsd_job: u64,
    /// The device manager's own job (0: none).
    devmgr_job: u64,
}

impl Services<'_> {
    /// Start `bin/<name>` with `roles` naming `handles`, which are consumed (and no longer `build`'s) once the spawn is made; a failure before that
    /// leaves them held.
    fn start(
        &self,
        build: &mut Build,
        name: &[u8],
        roles: &[(Role, u32)],
        handles: &[u64],
        extra: &[(&[u8], &[u8])],
    ) -> Result<u64, StartError> {
        self.start_gated(build, name, roles, handles, extra, None)
    }

    /// [`Services::start`] of a process that is bound to the process server through `gate` before it starts.
    fn start_gated(
        &self,
        build: &mut Build,
        name: &[u8],
        roles: &[(Role, u32)],
        handles: &[u64],
        extra: &[(&[u8], &[u8])],
        gate: Option<rt::pid::Gate>,
    ) -> Result<u64, StartError> {
        let mut path = [0u8; 4 + 255];
        let n = 4 + name.len();
        if n > path.len() {
            return Err(StartError::Code(31));
        }
        path[..4].copy_from_slice(b"bin/");
        path[4..n].copy_from_slice(name);
        let Some(image) = image_program(self.image_vmo, self.entries, &path[..n]) else {
            return Err(StartError::Code(31));
        };
        // (the services that log their start-up to the serial line stay quiet in a user's session)
        let mut st = proto::startup::Startup::of(&[name], roles)?;
        st.push_env(b"QUIET=1")?;
        for (k, v) in extra {
            st.push_var(k, v)?;
        }
        let bytes = st.encode_inline().map_err(|e| match e {
            proto::startup::StartupError::NoMemory => StartError::Memory,
            _ => StartError::Code(32),
        })?;
        // (the services of a user's session are quiet and its shell is the user's: none holds a debug resource, HD4)
        let job = if name == b"memfsd" {
            self.memfsd_job
        } else if name == b"devmgr" && self.devmgr_job != 0 {
            self.devmgr_job
        } else {
            self.session
        };
        for &h in handles {
            build.give(h); // (a spawn consumes them whether it succeeds or not)
        }
        let spawned = match gate {
            Some(g) => image.spawn_gated_exact(&bytes, handles, job, g),
            None => image.spawn_exact(&bytes, handles, job),
        };
        match spawned {
            Ok(p) => Ok(build.hold(p)),
            Err(e) => {
                rt::println!("sessiond: could not start {}: {e:?}", Lossy(name));
                Err(spawn_failed(e))
            }
        }
    }
}

/// What the shell's own account on memfsd may use (OD191): see where it is made. No count of connections or requests (QDEF2, OD409: the
/// 40 and 16 it had were counts, and a count is a limit a program of the session meets for no reason), only its held bytes. No file-bytes
/// limit of its own (OD197): its sibling, the programs' account, is limited to 6 MiB so the shell always has the rest of the pool.
const SHELL_ACCOUNT: svc::Limits = svc::Limits {
    conns: u32::MAX,
    held_bytes: 256 * 1024,
    inflight: u32::MAX,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

/// The account all the programs' accounts are made under: `profile::PROGRAMS_POOL`, which `profile::program_account` never asks more than.
const PROGRAMS_ACCOUNT: svc::Limits = profile::PROGRAMS_POOL;

pub fn kill_close(h: u64) {
    rt::sys::process_kill(h, -1);
    rt::sys::handle_close(h);
}

/// The authority a session manager needs from `init` and nothing the kernel gives only to its first process: a handle to the
/// root job (to make each session's job) and to the root resource (for the device manager).
pub struct Powers {
    pub root_job: u64,
    pub resource: u64,
    /// The attach channel to `memd` (T322), if `init` started one: a session opens its scope on it (`proto::memd::OP_SCOPE`). `None`: no memory policy.
    pub memd_attach: Option<u64>,
    /// The session manager's own connection to the process server (SGN6): the shell of each session is reserved on it, with a scope and a
    /// session of its own, and the session's launcher and `/proc` get connections of theirs made on it.
    pub pidd: u64,
}

/// The request ids of the session manager's calls on the attach channel (one at a time: they are made in turn).
static ATTACH_TXID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// Open this session's scope at `memd` (T322): its listener (the registry publishes `/svc/memd` with it), its job (for the figures the session's `/proc`
/// and `free` show) and the job it offers for marking (`init`'s manifest policy decides whether `memd` honours it). Returns the listener's other end,
/// and a connection to `memd` for `procd`. An error for want of room fails the login; any other leaves the session without a scope.
fn open_scope(attach: u64, session: u64, apps: u64) -> Result<(u64, u64), StartError> {
    use proto::memd as pm;
    use rt::abi::rights::Rights;
    use rt::sys;
    let dup = |h: u64, r: u32| made(sys::handle_duplicate(h, r), 38);
    let c = sys::channel_create();
    if c.status != 0 {
        return Err(refused(c.status, 30));
    }
    let (l_mine, l_theirs) = (c.a1 as u64, c.a2 as u64);
    let hs = [
        Ok(l_mine),
        dup(
            session,
            Rights::INSPECT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
        ),
        dup(
            apps,
            Rights::INSPECT.0
                | rt::abi::rights::JobRights::KILL.bits()
                | Rights::TRANSFER.0
                | Rights::DUPLICATE.0,
        ),
    ];
    if let Some(e) = hs.iter().find_map(|h| h.as_ref().err().copied()) {
        for h in hs.into_iter().flatten() {
            sys::handle_close(h);
        }
        sys::handle_close(l_theirs);
        return Err(e);
    }
    let hs = hs.map(|h| h.unwrap_or(0));
    let txid = ATTACH_TXID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // (the handles go with the request; a failed call leaves them with this one)
    let sent = match pm::encode_request(txid, pm::OP_SCOPE, &[1]) {
        Ok(req) => {
            let w = sys::channel_write(attach, req.as_ptr(), req.len(), hs.as_ptr(), hs.len());
            match w.status {
                0 => Ok(()),
                s => Err(refused(s, 38)),
            }
        }
        Err(_) => Err(StartError::Memory),
    };
    if let Err(e) = sent {
        for h in hs {
            sys::handle_close(h);
        }
        sys::handle_close(l_theirs);
        return Err(e);
    }
    let until = sys::clock_get() + 2000;
    let mut answer = Err(WITHOUT);
    let mut buf = [0u8; 64];
    while sys::object_wait(attach, rt::abi::signals::READABLE, until).status == 0 {
        let r = sys::channel_read(
            attach,
            buf.as_mut_ptr(),
            buf.len(),
            core::ptr::null_mut(),
            0,
        );
        if r.status != 0 {
            break;
        }
        if let Some(rep) = pm::decode_reply(&buf[..r.a1]) {
            if rep.txid == txid {
                answer = match rep.status {
                    pm::status::OK => Ok(()),
                    pm::status::NO_ROOM => Err(StartError::Memory),
                    _ => Err(WITHOUT),
                };
                break;
            }
        }
    }
    if let Err(e) = answer {
        sys::handle_close(l_theirs);
        return Err(e);
    }
    // the connection for `procd`: an open forwarded the way the registry forwards one
    let c = sys::channel_create();
    if c.status != 0 {
        sys::handle_close(l_theirs);
        return Err(refused(c.status, 30));
    }
    let (c_mine, c_theirs) = (c.a1 as u64, c.a2 as u64);
    let open = proto::file::Request {
        txid: 0,
        op: proto::file::op::OPEN,
        flags: 0,
        rights: proto::file::rights::READ,
        a: 0,
        b: 0,
        payload: &[],
    }
    .encode();
    let sent = match &open {
        Ok(open) => {
            let w = sys::channel_write(l_theirs, open.as_ptr(), open.len(), [c_theirs].as_ptr(), 1);
            match w.status {
                0 => Ok(()),
                s => Err(refused(s, 38)),
            }
        }
        Err(_) => Err(StartError::Memory),
    };
    if let Err(e) = sent {
        sys::handle_close(c_theirs);
        sys::handle_close(c_mine);
        sys::handle_close(l_theirs);
        return Err(e);
    }
    Ok((l_theirs, c_mine))
}

pub fn start_stack(
    powers: &Powers,
    term: Term,
    image_vmo: u64,
    entries: &[proto::bootimg::Entry],
    who: &Loaded,
) -> Result<Stack, StartError> {
    use rt::abi::rights::Rights;
    use rt::sys;
    let chan = |b: &mut Build| -> Result<(u64, u64), StartError> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(refused(c.status, 30));
        }
        Ok((b.hold(c.a1 as u64), b.hold(c.a2 as u64)))
    };
    let dup = |b: &mut Build, h: u64, r: u32, code: i32| -> Result<u64, StartError> {
        made(sys::handle_duplicate(h, r), code).map(|h| b.hold(h))
    };
    // The session's job, and under it the job the launcher makes every program's job in (S4.5). The session job sets no limit of its own (OD406,
    // OD409: limits are memory quotas, not counts, and a default is none): the services, the programs and the file server are bounded by the
    // machine and by `memd`, which refuses a commit the machine cannot hold and never kills a job its manifest did not mark. What bounds a
    // *user* is the profile's quota, on the `apps` job below.
    let root = made(sys::handle_duplicate(powers.root_job, Rights::SAME.0), 38)?;
    let session = sys::job_create(root, &sys::NO_LIMITS);
    sys::handle_close(root);
    let session = made(session, 38)?;
    let mut build = Build::new(session);
    let b = &mut build;
    // Policy (SCHED-SMP-SPEC 4.9): a session's programs stay in the normal band (at most 31) and have no real-time budget.
    // (`apps` below starts with these values, and the launcher lowers each program's job to 20.)
    // (its result is looked at: a session whose job could not be capped would give its programs the root's 63, and the pager's ceiling of 21 means nothing then)
    let sched = sys::job_set_sched(session, 31, 0, 1024);
    if sched.status != 0 {
        // (a job that keeps the root's 63 would put the programs above the pager's ceiling: no session)
        return Err(refused(sched.status, 50));
    }
    // The job every program of the session runs in carries the profile's quota and nothing else (`profile::apps_limits`: processes, pages, queued
    // IPC bytes and kernel bytes from `memory_mib` and `processes`; no limit on threads, jobs or objects). A session with no quota is unbounded.
    let apps = made(
        sys::job_create(session, &profile::apps_limits(who.profile.quota.as_ref())),
        38,
    )?;
    b.hold(apps);
    // The file server's own job under the session's (T294), with no limit but a prohibition: processes 1 and jobs 0 say "it makes no process and no
    // job" (a deny mask cannot say "no process but the one its parent made": it would bind `sessiond`'s own `process_create_in`). The file data it
    // keeps for the session's clients is bounded by memfs's own limits (IOL7), not by this job.
    let memfsd_job = made(
        sys::job_create(
            session,
            &[
                1,
                u64::MAX,
                u64::MAX,
                0,
                u64::MAX,
                u64::MAX,
                sys::KERNEL_BYTES_DERIVED,
                u64::MAX,
            ],
        ),
        38,
    )?;
    b.hold(memfsd_job);
    // NONPAGED jobs (T323, OD253): the services that page for the others (the device manager, and the block drivers it starts under `drivers` below)
    // are never paged themselves. `init`'s line holds the root resource, so only it derives the swap resource; it is made for one mark and closed.
    let mark_nonpaged = |job: u64| {
        let swap = sys::resource_swap(powers.resource);
        if swap.status != 0 {
            sys::debug_write(b"sessiond: no swap resource: a service job is not NONPAGED\n");
            return;
        }
        let swap = swap.a1 as u64;
        let marked = sys::job_set_nonpaged(swap, job);
        sys::handle_close(swap);
        if marked.status != 0 {
            sys::debug_write(b"sessiond: could not mark a service job NONPAGED\n");
        }
    };
    let mut services = Services {
        image_vmo,
        entries,
        session,
        memfsd_job,
        devmgr_job: 0,
    };
    // the process server (SGN6): the shell's PID, connection and bind token. It leads a session in a scope of its own, nested in the root: the
    // session's programs see each other and nothing else.
    let pid_refused = |e: i32| refused(rt::pid::kernel_status(e), 39);
    let mut shell = {
        use proto::pid::reserve as r;
        rt::pid::reserve(powers.pidd, r::NEW_SCOPE | r::NEW_SESSION | r::AUTOREAP)
            .map_err(pid_refused)?
    };
    // the launcher: its only client is the shell
    let (launch_sh, launch_theirs) = chan(b)?;
    // (the launcher gets the right to make jobs and processes under `apps`, nothing more)
    let apps_for_launcher = sys::handle_duplicate(apps, Rights::MANAGE.0 | Rights::TRANSFER.0);
    // the memory policy (T322): this session's scope at `memd`; the programs' job is offered for `oom: kill`, which `init`'s manifest policy may honour
    let scope = match powers.memd_attach {
        Some(a) => optional(open_scope(a, session, apps))?,
        None => None,
    };
    // (an error that ends the start closes both ends of the scope's connections, so that `memd` drops the scope and its mark)
    if let Some((listener, conn)) = &scope {
        b.hold(*listener);
        b.hold(*conn);
    }
    b.close(apps);
    let apps_for_launcher = b.hold(made(apps_for_launcher, 39)?);
    let binder = b.hold(rt::pid::binder(powers.pidd).map_err(pid_refused)?);
    // the clock page and the clock object (SGN5, CLK1): made here, since the launcher starts before `clockd`. `clockd` is given them to write and
    // set, the launcher a read-only view of the page and the clock object without SET: WAIT (its step) and INSPECT (arming a timer on it), which it
    // passes on to every program. A program's handle also has TRANSFER (its starter's message could not carry it without) and DUPLICATE
    // (`process_clone_handles` gives a `fork` child only the handles that have it); none sets the clock.
    let clock_page = b.hold(made(sys::vmo_create(1), 39)?);
    let clock_object = b.hold(made(sys::clock_create(), 39)?);
    let page_view = dup(
        b,
        clock_page,
        Rights::READ.0
            | rt::abi::rights::VmoRights::MAP.bits()
            | Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::INSPECT.0,
        39,
    )?;
    let object_view = dup(
        b,
        clock_object,
        Rights::WAIT.0 | Rights::DUPLICATE.0 | Rights::TRANSFER.0 | Rights::INSPECT.0,
        39,
    )?;
    // (DL1: the boot image, narrowed, for `lib/libos.so`: what the launcher starts a dynamic program as)
    let interpreter = b.hold(rt::spawn::interpreter_image(image_vmo).map_err(|s| refused(s, 34))?);
    // (DL1: the session's loader service is `memfsd`'s, over `/lib`: the launcher holds one end of it and clones it for each dynamic program)
    let (ld_launcher, ld_memfsd) = chan(b)?;
    let launcher = services.start(
        b,
        b"launcher",
        &[
            (Role::ServiceLaunch, 0),
            (Role::Job, 1),
            (Role::ServicePid, 2),
            (Role::Clock, 3),
            (Role::ClockStep, 4),
            (Role::BootImage, 5),
            (Role::LoaderService, 6),
        ],
        &[
            launch_theirs,
            apps_for_launcher,
            binder,
            page_view,
            object_view,
            interpreter,
            ld_launcher,
        ],
        &[],
    )?;
    // the filesystem: init clones one connection for the shell and lets go of the root
    let (fs_mine, fs_theirs) = chan(b)?;
    let image_dup = dup(b, image_vmo, Rights::SAME.0, 34)?;
    // the profile's home is `/home` in this session
    let memfsd = services.start(
        b,
        b"memfsd",
        &[
            (Role::ServiceFs, 0),
            (Role::BootImage, 1),
            (Role::LoaderService, 2),
        ],
        &[fs_theirs, image_dup, ld_memfsd],
        &[(b"HOME_SRC", who.profile.home.as_bytes())],
    );
    // (the process holds its job now; ours is not needed)
    b.close(memfsd_job);
    let memfsd = memfsd?;
    // The accounts on memfsd (OD191, R-SPEC section 3), two siblings under its pool: one for what the shell holds
    // itself (its root, its working directory, its `/tmp`, a few transient opens), so that nothing a program does can stop the shell
    // from starting the next one; and one the shell mints each program's account from (`Role::FsRoot`), under which all programs
    // together stay. Only the connection used to make them is in the root account, and it is closed here.
    let mut boot_root = rt::fs::Fs::new(fs_mine);
    let account = |root: &mut rt::fs::Fs, a: &svc::Limits, rights: u32, what: &str| {
        root.account(
            a.conns,
            a.inflight,
            a.held_bytes,
            a.file_bytes_wire(),
            rights,
        )
        .map_err(|e| {
            rt::println!("sessiond: {what} account on memfsd failed: {e:?}");
            fs_failed(e)
        })
    };
    let mut root = account(
        &mut boot_root,
        &SHELL_ACCOUNT,
        proto::file::rights::ALL,
        "the shell's",
    )?;
    b.hold(root.ch);
    let programs_root = account(
        &mut boot_root,
        &PROGRAMS_ACCOUNT,
        proto::file::rights::ALL & !proto::file::rights::PUBLISH,
        "the programs'",
    )?;
    b.hold(programs_root.ch);
    b.give(fs_mine);
    boot_root.close();
    let sh_fs = root
        .clone_conn(
            proto::file::rights::READ
                | proto::file::rights::ENUMERATE
                | proto::file::rights::EXECUTE,
        )
        .map_err(|e| {
            rt::println!("sessiond: clone of the root failed: {e:?}");
            fs_failed(e)
        })?;
    b.hold(sh_fs.ch);
    // `/tmp`: a writable connection for the shell, which makes each program a private directory in it (UV2)
    let tmp_conn = root.open(
        b"tmp",
        proto::file::flags::DIRECTORY,
        proto::file::rights::READ
            | proto::file::rights::WRITE
            | proto::file::rights::CREATE
            | proto::file::rights::ENUMERATE
            | proto::file::rights::EXECUTE,
    );
    b.give(root.ch);
    root.close();
    let tmp_conn = optional(tmp_conn.map_err(fs_failed))?;
    if let Some(t) = &tmp_conn {
        b.hold(t.ch);
    }
    let mut others = [0u64; OTHERS];
    let mut n_others = 0;
    let mut keep = |p: u64| {
        if let Some(slot) = others.get_mut(n_others) {
            *slot = p;
            n_others += 1;
        }
    };
    // `/dev`: the device directory server, one connection for the shell (best effort)
    let dev_conn = optional((|| -> Result<rt::fs::Fs, StartError> {
        let (dev_mine, dev_theirs) = chan(b)?;
        keep(services.start(b, b"devd", &[(Role::ServiceFs, 0)], &[dev_theirs], &[])?);
        let mut d = rt::fs::Fs::new(dev_mine);
        let c = d
            .clone_conn(
                proto::file::rights::READ
                    | proto::file::rights::WRITE
                    | proto::file::rights::ENUMERATE,
            )
            .map_err(fs_failed);
        b.give(dev_mine);
        d.close();
        c
    })())?;
    if let Some(d) = &dev_conn {
        b.hold(d.ch);
    }
    // `/proc`: the process directory server (UV6). It gets the session job (to inspect, nothing else) and a connection to the process server
    // that only looks, with the view of the shell's scope; the shell gets one connection to its root.
    let shell_pid = shell.pid;
    let proc_conn = optional((|| -> Result<rt::fs::Fs, StartError> {
        let (root_mine, root_theirs) = chan(b)?;
        let viewer = b.hold(rt::pid::viewer(powers.pidd, shell_pid).map_err(pid_refused)?);
        let job = dup(b, session, Rights::INSPECT.0 | Rights::TRANSFER.0, 38)?;
        let mut roles = [
            (Role::ServiceFs, 0),
            (Role::Job, 1),
            (Role::ServicePid, 2),
            (Role::ServiceMemd, 3),
        ];
        let mut hs = [root_theirs, job, viewer, 0];
        let n = match &scope {
            Some((_, conn)) => {
                hs[3] = *conn;
                4
            }
            None => {
                roles[3] = (Role::ServicePid, 2);
                3
            }
        };
        keep(services.start(b, b"procd", &roles[..n], &hs[..n], &[])?);
        let mut d = rt::fs::Fs::new(root_mine);
        let c = d
            .clone_conn(proto::file::rights::READ | proto::file::rights::ENUMERATE)
            .map_err(fs_failed);
        b.give(root_mine);
        d.close();
        c
    })())?;
    if let Some(c) = &proc_conn {
        b.hold(c.ch);
    }
    // the console server: the serial line, the terminal socket, the control channel (a session with a terminal socket of its
    // own has none: its shell reads a script from the socket)
    let mut term_init: Option<u64> = None;
    let (consoled, tty_sh, ctl_sh) = match term {
        Term::Serial(serial) | Term::Backend(serial) => {
            let tty = sys::socket_create();
            if tty.status != 0 {
                return Err(refused(tty.status, 36));
            }
            let (tty_console, tty_sh) = (b.hold(tty.a1 as u64), b.hold(tty.a2 as u64));
            let (ctl_console, ctl_sh) = chan(b)?;
            let serial_dup = dup(b, serial, Rights::SAME.0, 37)?;
            // (the terminal is the shell's session's (SGN10): the console server gets the end of a channel to the process server
            // that can only raise that terminal's keys, and the escape key, which nothing in the session can change)
            let keys = b.hold(rt::pid::terminal(powers.pidd, shell.pid).map_err(pid_refused)?);
            let roles = [
                (Role::Serial, 0),
                (Role::Tty, 1),
                (Role::ServiceConsole, 2),
                (Role::Terminal, 3),
                (Role::ServiceTerm, 4),
            ];
            let mut hs = [serial_dup, tty_console, ctl_console, keys, 0];
            let mut n = 4;
            let mut digits = [0u8; 3];
            let mut at = digits.len();
            let mut key = who.profile.escape_key.unwrap_or(0);
            loop {
                at -= 1;
                digits[at] = b'0' + key % 10;
                key /= 10;
                if key == 0 {
                    break;
                }
            }
            let mut env: [(&[u8], &[u8]); 2] = [(b"ESCAPE_KEY", &digits[at..]), (b"", b"")];
            let mut vars = 1;
            if matches!(term, Term::Backend(_)) {
                let (mine, theirs) = chan(b)?;
                term_init = Some(mine);
                hs[4] = theirs;
                n = 5;
                env[1] = (b"DETACHABLE", b"1");
                vars = 2;
            }
            let consoled = services.start(b, b"consoled", &roles[..n], &hs[..n], &env[..vars])?;
            (Some(consoled), tty_sh, Some(ctl_sh))
        }
        Term::Socket(h) => (None, h, None),
    };
    // the volumes (FS-SPEC 5d, 5e): the device manager, the registry, the clock and the volume manager, best effort: a machine
    // with no disk, or a service that does not start, leaves the session without volumes and nothing else changed. A session on a socket has
    // the clock alone (FS-SPEC 7: every program holds the page and the event): the device manager for the real-time clock and the registry
    // `clockd` publishes to, whose channels stay here. The shell is given neither, so its programs cannot set the clock or reach a device.
    let with_volumes = matches!(term, Term::Serial(_) | Term::Backend(_));
    if with_volumes {
        // (`stop_stack` syncs the volumes and must not be refused room: it is taken now, and a login it is refused for fails)
        rt::fs::reserve_buffers().map_err(fs_failed)?;
    }
    let volumes = optional((|| -> Result<(rt::fs::Fs, rt::fs::Fs), StartError> {
        let res = dup(b, powers.resource, Rights::SAME.0, 38)?;
        let (dm_mine, dm_theirs) = chan(b)?;
        // the job the manager makes each driver's job under (IOMMU10): a child of the session's, to make jobs in and nothing more. A session on a
        // socket gives none, and its manager then leaves the bus alone: it is for the real-time clock only
        let for_mgr = if with_volumes {
            let drivers = b.hold(made(sys::job_create(session, &sys::NO_LIMITS), 38)?);
            mark_nonpaged(drivers);
            if let Some(dj) = optional(made(sys::job_create(session, &sys::NO_LIMITS), 38))? {
                mark_nonpaged(dj);
                services.devmgr_job = b.hold(dj);
            }
            let for_mgr = sys::handle_duplicate(drivers, Rights::MANAGE.0 | Rights::TRANSFER.0);
            b.close(drivers);
            Some(b.hold(made(for_mgr, 38)?))
        } else {
            None
        };
        let res_dup = dup(b, res, Rights::SAME.0, 38)?;
        let image_dup = dup(b, image_vmo, Rights::SAME.0, 34)?;
        let roles = [
            (Role::Resource, 0),
            (Role::BootImage, 1),
            (Role::ServiceDevmgr, 2),
            (Role::Job, 3),
        ];
        let mut give = [res_dup, image_dup, dm_theirs, 0];
        let n = match for_mgr {
            Some(j) => {
                give[3] = j;
                4
            }
            None => 3,
        };
        keep(services.start(b, b"devmgr", &roles[..n], &give[..n], &[])?);
        b.close(res);
        let (reg_mine, reg_theirs) = chan(b)?;
        keep(services.start(
            b,
            b"registryd",
            &[(Role::ServiceRegistry, 0)],
            &[reg_theirs],
            &[],
        )?);
        let mut reg = rt::fs::Fs::new(reg_mine);
        // `/svc/memd` (T322): the registry forwards the opens of it to this session's scope at `memd` (the volume servers register as pagers through it)
        if let Some((listener, _)) = scope.as_ref().filter(|_| with_volumes) {
            if let Some(l) = optional(dup(b, *listener, Rights::SAME.0, 38))? {
                b.give(l); // (a publish takes it, and closes it if it fails)
                optional(reg.publish(b"memd", l).map_err(fs_failed))?;
            }
        }
        // the clock service is a second client of the device manager
        let (cd_mine, cd_theirs) = chan(b)?;
        let req = proto::devmgr::encode_connect(1)?;
        // (a call: the device manager answers or dies, so there is no deadline, which would cost the session its clock on a slow machine)
        let mut rb = [0u8; 16];
        let answer = rt::rpc::call(dm_mine, &req, &[cd_theirs], &mut rb, &mut [], u64::MAX);
        // (sent or not: PEER_CLOSED does not say which, and a handle value is never used again, so closing a gone one does nothing)
        b.close(cd_theirs);
        let n = match answer {
            Ok((n, _)) => n,
            Err(e) => return Err(refused(e.status(), 30)),
        };
        // (refused for room, the device manager closed the clock's end: the login fails rather than go without a clock unsaid)
        use proto::devmgr::Status as Dm;
        if matches!(
            proto::devmgr::decode_reply(&rb[..n]),
            Some((_, Dm::NoMemory | Dm::Quota))
        ) {
            return Err(StartError::Memory);
        }
        let clock_pub = reg
            .clone_conn(proto::file::rights::ALL)
            .map_err(fs_failed)?;
        b.hold(clock_pub.ch);
        // (the channel the session calls `clockd` on, to hear that the clock page holds the time)
        let (ready_mine, ready_theirs) = chan(b)?;
        keep(services.start(
            b,
            b"clockd",
            &[
                (Role::ServiceDevmgr, 0),
                (Role::ServiceRegistry, 1),
                (Role::Clock, 2),
                (Role::ClockStep, 3),
                (Role::Ready, 4),
            ],
            &[
                cd_mine,
                clock_pub.ch,
                clock_page,
                clock_object,
                ready_theirs,
            ],
            &[],
        )?);
        // no program of the session is to run before the clock is set (the shell is started below): a call that `clockd` answers once the page
        // holds the time. A call, so that `clockd` runs at our priority meanwhile; no deadline, as it answers or ends (PEER_CLOSED)
        let mut heard = [0u8; 4];
        let said = rt::rpc::call(
            ready_mine,
            &1u32.to_le_bytes(),
            &[],
            &mut heard,
            &mut [],
            u64::MAX,
        );
        b.close(ready_mine);
        match said {
            Ok(_) => {}
            Err(e) if e.status() == rt::abi::status::Status::PeerClosed.code() => {
                rt::println!("sessiond: clockd did not set the clock");
            }
            Err(e) => return Err(refused(e.status(), 30)),
        }
        if !with_volumes {
            // (the services end when their first client goes: held as long as the session, and closed with it)
            keep(dm_mine);
            keep(reg.ch);
            return Err(WITHOUT);
        }
        // the AF_UNIX record service (D31): a socket description that several processes hold has its state here
        let unix_pub = reg
            .clone_conn(proto::file::rights::ALL)
            .map_err(fs_failed)?;
        b.hold(unix_pub.ch);
        keep(services.start(
            b,
            b"unixd",
            &[(Role::ServiceRegistry, 0)],
            &[unix_pub.ch],
            &[],
        )?);
        let vol_pub = reg
            .clone_conn(proto::file::rights::ALL)
            .map_err(fs_failed)?;
        b.hold(vol_pub.ch);
        let image_dup = dup(b, image_vmo, Rights::SAME.0, 34)?;
        keep(services.start(
            b,
            b"volmgr",
            &[
                (Role::ServiceDevmgr, 0),
                (Role::ServiceRegistry, 1),
                (Role::BootImage, 2),
            ],
            &[dm_mine, vol_pub.ch, image_dup],
            &[],
        )?);
        // the shell may open volumes and may not publish
        let sh_reg = reg
            .clone_conn(proto::file::rights::ALL & !proto::file::rights::PUBLISH)
            .map_err(fs_failed)?;
        b.hold(sh_reg.ch);
        // (`reg_mine` stays held until the stack takes the connection)
        Ok((reg, sh_reg))
    })())?;
    // (devmgr holds its job now, if it started; ours is not needed)
    if services.devmgr_job != 0 {
        b.close(services.devmgr_job);
        services.devmgr_job = 0;
    }
    // (the registry holds the scope's listener now, or there is no registry: this one is not needed)
    if let Some((listener, _)) = &scope {
        b.close(*listener);
    }
    let (registry, sh_registry) = match volumes {
        Some((r, s)) => (Some(r), Some(s)),
        None => (None, None),
    };
    let mut roles = [(Role::Tty, 0u32); 16];
    let mut hs = [0u64; 16];
    let mut n = 0usize;
    // (a role and the handle it names, at the next place)
    let mut add = |role: Role, h: u64| {
        // INVARIANT: the shell is given at most eleven handles
        roles[n] = (role, n as u32);
        hs[n] = h;
        n += 1;
    };
    add(Role::Tty, tty_sh);
    add(Role::ServiceFs, sh_fs.ch);
    add(Role::ServiceLaunch, launch_sh);
    let mut halt_init = None;
    if let Some(ctl_sh) = ctl_sh {
        let (hi, halt_sh) = chan(b)?;
        halt_init = Some(hi);
        add(Role::ServiceConsole, ctl_sh);
        add(Role::ServiceInit, halt_sh);
    }
    if let Some(r) = &sh_registry {
        add(Role::ServiceRegistry, r.ch);
    }
    if let Some(t) = &tmp_conn {
        add(Role::TmpDir, t.ch);
    }
    add(Role::FsRoot, programs_root.ch);
    if let Some(d) = &dev_conn {
        add(Role::DevDir, d.ch);
    }
    if let Some(c) = &proc_conn {
        add(Role::ProcDir, c.ch);
    }
    add(Role::Process, b.hold(shell.take_conn()));
    let gate = rt::pid::Gate::new(
        powers.pidd,
        shell.take_token(),
        rt::pid::name_strings(who.profile.shell.as_bytes(), session),
        proc_conn.as_ref().map_or(0, |c| c.ch),
    );
    let sh = services.start_gated(
        b,
        who.profile.shell.as_bytes(),
        &roles[..n],
        &hs[..n],
        &[(b"PROFILE", who.text.as_bytes())],
        Some(gate),
    )?;
    // the stack takes what is left of the start: every process, and the channels it answers on
    for h in [launcher, memfsd, sh]
        .into_iter()
        .chain(consoled)
        .chain(halt_init)
        .chain(term_init)
        .chain(registry.as_ref().map(|r| r.ch))
        .chain(others.into_iter().filter(|&h| h != 0))
    {
        b.give(h);
    }
    b.done = true;
    Ok(Stack {
        session,
        memfsd,
        launcher,
        consoled,
        sh,
        halt: halt_init,
        registry,
        term: term_init,
        others,
    })
}

/// The volumes as [`proto::volsync`] walks them.
struct Registry<'a>(&'a mut rt::fs::Fs);

impl proto::volsync::Volumes for Registry<'_> {
    type Error = rt::fs::FsError;

    fn page(&mut self, after: &[u8], name: &mut dyn FnMut(&[u8])) -> Result<(), Self::Error> {
        self.0.read_dir_names(after, name)
    }

    fn sync(&mut self, name: &[u8]) {
        use proto::file::status;
        let done = self
            .0
            .open(
                name,
                proto::file::flags::DIRECTORY,
                proto::file::rights::READ | proto::file::rights::WRITE,
            )
            .and_then(|mut v| {
                let done = v.sync();
                v.close();
                done
            });
        match done {
            Ok(()) => {}
            // (listed, and its server is gone: nothing to make durable; the open is not made to wait)
            Err(e)
                if [status::NOT_FOUND, status::UNAVAILABLE].contains(&e.status())
                    || e.status() == rt::abi::status::Status::PeerClosed.code() => {}
            Err(e) => rt::println!("sessiond: {} was not synced: {e}", Lossy(name)),
        }
    }
}

/// End a session: stop the shell first (which closes the terminal and so ends the console server
/// once it has flushed the serial line), then the rest.
pub fn stop_stack(mut s: Stack) {
    use rt::sys;
    // make every volume durable before the session's processes are killed (a volume server commits a couple of seconds
    // after a change; ending the session would lose that). No room is taken here: `start_stack` took it.
    if let Some(mut r) = s.registry.take() {
        if let Err(e) = proto::volsync::sync_volumes(&mut Registry(&mut r)) {
            rt::println!("sessiond: the volumes could not be listed to sync them: {e}");
        }
        r.close();
    }
    sys::process_kill(s.sh, -1);
    if let Some(c) = s.consoled {
        let w = sys::object_wait(c, rt::abi::signals::TERMINATED, sys::clock_get() + 2000);
        let _ = w;
    }
    for h in [Some(s.sh), s.consoled, Some(s.launcher), Some(s.memfsd)]
        .into_iter()
        .flatten()
    {
        kill_close(h);
    }
    // Whatever else the session started (programs the shell left behind) goes too, and nothing
    // can start in it any more.
    sys::job_kill(s.session, -1);
    sys::handle_close(s.session);
    for h in s.others.into_iter().filter(|&h| h != 0) {
        sys::handle_close(h);
    }
    for h in s.halt.into_iter().chain(s.term) {
        sys::handle_close(h);
    }
}

/// The supervisor (S4-SPEC section 10): start `memfsd`, `launcher`, `consoled` and `sh`; when the
/// shell exits (or any service dies) end the session and start a fresh one; on `halt` end it and
/// return 0, which lets the kernel run its leak checks and power off. A start refused for room fails
/// that login only (the module comment).
pub fn supervise(
    powers: &Powers,
    serial: u64,
    image_vmo: u64,
    img: &[u8],
    entries: &[proto::bootimg::Entry],
    recovery: bool,
) -> i32 {
    let mut profiles = load_profiles(img, entries);
    if profile::check_homes_distinct(profiles.iter().map(|l| &l.profile)).is_err() {
        rt::sys::debug_write(b"sessiond: two profiles share a home\n");
        return 43;
    }
    // the manifest: whether this image enables autologin (development images only)
    let manifest = image_entry(img, entries, b"etc/boot")
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("");
    let autologin_enabled = manifest.lines().any(|l| l.trim() == "autologin=on");
    // `authd`: the only process that holds credential verifiers; this manager asks it and never sees one
    let Some(authd) = start_authd(image_vmo, entries, recovery) else {
        rt::sys::debug_write(b"sessiond: authd could not start\n");
        return 46;
    };
    let mut console = Login::new(serial);
    use rt::abi::signals;
    use rt::sys;
    // Consecutive sessions that ended because a service died (a shell that exits is normal and
    // never counted): a crash loop is given up after this many.
    let mut failures = 0;
    loop {
        if failures > 20 {
            sys::debug_write(b"sessiond: giving up after repeated service failures\n");
            return 40;
        }
        let (who, autologin) = match choose_profile(
            &mut console,
            &authd,
            &mut profiles,
            autologin_enabled,
            recovery,
        ) {
            Ok(w) => w,
            Err(code) => return code,
        };
        let Some(who) = profiles.get(who) else {
            return 49;
        };
        let port = sys::port_create();
        if port.status != 0 {
            if !room(port.status) {
                return 41;
            }
            if let Err(code) = console.refused(autologin) {
                return code;
            }
            continue;
        }
        let port = port.a1 as u64;
        let stack = match start_stack(powers, Term::Serial(serial), image_vmo, entries, who) {
            Ok(s) => s,
            Err(e) => {
                sys::handle_close(port);
                sys::debug_write(b"sessiond: the session could not start\n");
                match e {
                    StartError::Memory => {
                        if let Err(code) = console.refused(autologin) {
                            return code;
                        }
                    }
                    // (a service that ended while starting, most likely for memory: the login fails, and is not tried again by a timer)
                    // (not counted against `failures`: every further try is the user's own)
                    StartError::Ended => {
                        console.say("login failed: the session could not start\r\n");
                        if let Err(code) = console.wait_to_retry(autologin) {
                            return code;
                        }
                    }
                    StartError::Code(code) => return code,
                }
                continue;
            }
        };
        let watched = [
            Some(stack.sh),
            stack.consoled,
            Some(stack.launcher),
            Some(stack.memfsd),
        ];
        // (a watch that is refused would leave the session unsupervised)
        let mut unwatched = 0;
        for (i, h) in watched.iter().enumerate() {
            if let Some(h) = h {
                let r = sys::port_bind(port, *h, signals::TERMINATED, i as u64);
                if r.status != 0 {
                    unwatched = r.status;
                }
            }
        }
        if let Some(h) = stack.halt {
            let r = sys::port_bind(port, h, signals::READABLE, 9);
            if r.status != 0 {
                unwatched = r.status;
            }
        }
        // (the orphans of the session's programs are this process's to reap, as the process server says they end: SGN7)
        let r = sys::port_bind(
            port,
            powers.pidd,
            signals::READABLE | proto::pid::ASK,
            KEY_ORPHANS,
        );
        if r.status != 0 {
            unwatched = r.status;
        }
        if unwatched != 0 {
            stop_stack(stack);
            sys::handle_close(port);
            if !room(unwatched) {
                return 42;
            }
            if let Err(code) = console.refused(autologin) {
                return code;
            }
            continue;
        }
        let asked = rt::pid::Asked::new();
        let r = loop {
            let r = sys::port_wait(port, u64::MAX);
            if r.status != 0 || r.a1 as u64 != KEY_ORPHANS {
                break r;
            }
            reap_orphans(powers.pidd, &asked);
        };
        sys::handle_close(port);
        if r.status != 0 {
            stop_stack(stack);
            return 42;
        }
        // the exit code of the server that ended, if one did (the order of the reports is not the order of the ends: `session_end`)
        let ended = match r.a1 as u64 {
            supervise::KEY_CONSOLED => stack.consoled,
            supervise::KEY_LAUNCHER => Some(stack.launcher),
            supervise::KEY_MEMFSD => Some(stack.memfsd),
            _ => None,
        };
        let exit = ended.and_then(|p| {
            let e = sys::process_exit_code(p);
            (e.status == 0).then_some(e.a1 as u64)
        });
        let end = supervise::session_end(r.a1 as u64, exit);
        match end {
            supervise::SessionEnd::Halt => {
                // `halt`: leave only if the message really was a halt
                let mut b = [0u8; 8];
                let m = sys::channel_read(
                    stack.halt.unwrap_or(0),
                    b.as_mut_ptr(),
                    b.len(),
                    core::ptr::null_mut(),
                    0,
                );
                stop_stack(stack);
                if m.status == 0 && &b[..m.a1] == b"halt" {
                    return 0;
                }
                sys::debug_write(b"sessiond: a bad halt message\n");
            }
            supervise::SessionEnd::ShellEnded => {
                // the shell ended (exit, Ctrl-D, crash): a fresh session
                failures = 0;
                stop_stack(stack);
            }
            supervise::SessionEnd::ServiceDied => {
                // (which one and how, so that a surprise names itself)
                rt::println!(
                    "sessiond: a service died, restarting the session (watch {}, exit {:?})",
                    r.a1,
                    exit.map(|e| e as i64)
                );
                failures += 1;
                stop_stack(stack);
            }
        }
        // (a short pause, longer the more often a service has failed in a row)
        io::nap(50 * (1 + failures));
    }
}

/// The channel to `authd` and the process behind it.
pub struct Authd {
    pub ch: u64,
    /// The next number for a request that changes state (OD208): `authd` checks that it is there and nothing more (OD421).
    next_id: core::cell::Cell<u32>,
}

/// **Start-up**: a refusal of the manager's own memory aborts.
pub fn start_authd(
    image_vmo: u64,
    entries: &[proto::bootimg::Entry],
    recovery: bool,
) -> Option<Authd> {
    use rt::abi::rights::Rights;
    let bin = image_program(image_vmo, entries, b"bin/authd")?;
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return None;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    let image = rt::sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if image.status != 0 {
        return None;
    }
    let startup = proto::startup::Startup::with(
        &[b"authd"],
        if recovery { &[b"RECOVERY=1"] } else { &[] },
        &[],
        &[(Role::ServiceAuth, 0), (Role::BootImage, 1)],
    )
    .or_abort("authd's startup message");
    let bytes = startup.encode_inline().ok()?;
    bin.spawn(&bytes, &[theirs, image.a1 as u64]).ok()?;
    Some(Authd {
        ch: mine,
        next_id: core::cell::Cell::new(1),
    })
}

/// What `authd` answered, in the caller's frame: reading it takes no room, so nothing can fail after `authd` has acted.
pub struct Reply {
    buf: [u8; 128],
    n: usize,
}

impl Reply {
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.n]
    }
}

impl Authd {
    /// One request, one reply, a `channel_call` made once with no deadline (a lost `authd` answers `gone`). `NoMemory`: the call was refused
    /// for room, which is no answer of `authd`'s.
    pub fn ask(&self, req: &str) -> Result<Reply, NoMemory> {
        let mut buf = [0u8; 128];
        let n = match rt::rpc::call(self.ch, req.as_bytes(), &[], &mut buf, &mut [], u64::MAX) {
            Ok((n, _)) => n.min(buf.len()),
            Err(e) if room(e.status()) => return Err(NoMemory),
            Err(_) => {
                buf[..4].copy_from_slice(b"gone");
                4
            }
        };
        Ok(Reply { buf, n })
    }

    /// One credential set, `authd`'s only request that changes state: it carries a number first (OD208), which `authd` checks and nothing more
    /// (this client waits for the reply without a timeout and never sends a request again).
    pub fn set(&self, name: &str, pw: &str) -> Result<Reply, NoMemory> {
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1).max(1));
        let mut req = FString::new();
        try_format!(&mut req, "set {id} {name} {pw}")?;
        self.ask(&req)
    }

    pub fn count(&self) -> Result<usize, NoMemory> {
        Ok(core::str::from_utf8(self.ask("count")?.bytes())
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0))
    }
}

/// The most bytes of a line typed at a prompt (less than the console's `CANON_MAX`): what `authd`'s request has room for.
const LINE_MAX: usize = 200;

/// Why there is no line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineError {
    /// The terminal is gone.
    Gone,
    /// The serial line's read failed with this status (WN7): a defect, not a terminal that left.
    Failed(i32),
    Memory,
    /// The manager ends, with this code.
    Exit(i32),
}

/// The login prompts, on the serial line (before the console server of a session exists, and after it is gone).
pub struct Login {
    pub serial: u64,
    reader: LineReader,
}

/// The serial socket as the line reader takes it.
struct SerialSocket(u64);

impl Serial for SerialSocket {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        io::read(self.0, buf).map_err(|e| match e {
            io::IoError::PeerClosed => rt::abi::status::Status::PeerClosed.code(),
            io::IoError::NoMemory => rt::abi::status::Status::NoMemory.code(),
            io::IoError::Other(s) => s,
        })
    }

    fn echo(&mut self, text: &str) {
        let _ = io::write_all(self.0, text.as_bytes());
    }
}

/// The code the manager ends with when there are no more lines; a read that failed is said, with its status.
fn end_of_lines(e: ReadEnd) -> i32 {
    if let ReadEnd::Failed(status) = e {
        rt::println!("sessiond: the console's read failed: status {status}");
    }
    e.exit_code()
}

impl Login {
    pub fn new(serial: u64) -> Login {
        Login {
            serial,
            reader: LineReader::new(),
        }
    }

    pub fn say(&self, text: &str) {
        let _ = io::write_all(self.serial, text.as_bytes());
    }

    /// One line into `out`, its length (echoed unless `secret`). Takes no room.
    fn read_line(&mut self, secret: bool, out: &mut [u8; LINE_MAX]) -> Result<usize, LineError> {
        self.reader
            .read_line(&mut SerialSocket(self.serial), secret, out)
            .map_err(|e| match e {
                ReadEnd::Gone => LineError::Gone,
                ReadEnd::Failed(status) => LineError::Failed(status),
            })
    }

    /// Show `prompt`, read one line (echoed unless `secret`).
    pub fn line(&mut self, prompt: &str, secret: bool) -> Result<FString, LineError> {
        self.say(prompt);
        let mut buf = [0u8; LINE_MAX];
        let n = self.read_line(secret, &mut buf)?;
        lossy(&buf[..n]).map_err(|NoMemory| LineError::Memory)
    }

    /// A login was refused for room: said, and, where nothing else would wait for the user (an autologin), Enter is what asks for it again.
    /// `Err` is the manager's exit code (the terminal is gone, or its read failed).
    pub fn refused(&mut self, autologin: bool) -> Result<(), i32> {
        rt::sys::debug_write(b"sessiond: login failed: out of memory\n");
        self.say("login failed: out of memory\r\n");
        self.wait_to_retry(autologin)
    }

    /// After a start that failed: the next one is the user's to ask for (nothing is tried again by itself).
    pub fn wait_to_retry(&mut self, autologin: bool) -> Result<(), i32> {
        if autologin {
            self.say("press Enter to try again\r\n");
            let mut buf = [0u8; LINE_MAX];
            match self.read_line(false, &mut buf) {
                Ok(_) => {}
                Err(LineError::Failed(s)) => return Err(end_of_lines(ReadEnd::Failed(s))),
                Err(_) => return Err(end_of_lines(ReadEnd::Gone)),
            }
        }
        Ok(())
    }
}

/// A profile for the first user, made by the setup session: the image's shared home, no extra program grants.
pub fn setup_profile(name: &str) -> Result<Option<Loaded>, NoMemory> {
    let mut text = FString::new();
    try_format!(
        &mut text,
        "{{ \"name\": \"{name}\", \"uid\": 1000, \"home\": \"home\" }}"
    )?;
    match profile::Profile::parse(&text) {
        Ok(p) => Ok(Some(Loaded { profile: p, text })),
        Err(profile::ProfileError::NoMemory) => Err(NoMemory),
        Err(_) => Ok(None),
    }
}

/// One round of the prompts: `Ok(Some)` the profile (its index, and whether it was logged in without asking), `Ok(None)` ask again.
fn prompt(
    console: &mut Login,
    authd: &Authd,
    profiles: &mut FVec<Loaded>,
    step: Step,
) -> Result<Option<(usize, bool)>, LineError> {
    let find = |profiles: &FVec<Loaded>, name: &str| {
        profiles.iter().position(|l| *l.profile.name == *name)
    };
    let memory = |NoMemory| LineError::Memory;
    match step {
        Step::Autologin(i) => {
            if let Some(l) = profiles.get(i) {
                rt::println!("sessiond: autologin: {}", l.profile.name);
            }
            Ok(Some((i, true)))
        }
        // (the caller ends the manager for these two)
        Step::Locked => Ok(None),
        Step::Setup => {
            // the setup session: it can create the first profile and its credential, and nothing else
            let mut setup = auth::boot::Setup::new();
            console.say("setup: this system has no users yet\r\n");
            loop {
                let name = console.line("new user name: ", false)?;
                let Ok(name) = setup.create(&name) else {
                    console.say("that name will not do (lower case letters, digits, - and _)\r\n");
                    continue;
                };
                // (the profile and its place are made before the credential, so that a refusal changes nothing)
                let Some(l) = setup_profile(name).map_err(memory)? else {
                    return Err(LineError::Exit(49));
                };
                profiles.try_reserve(1).map_err(memory)?;
                let pw = console.line("password: ", true)?;
                if authd.set(name, &pw).map_err(memory)?.bytes() != b"ok" {
                    console.say("the credential could not be set\r\n");
                    return Err(LineError::Exit(44));
                }
                profiles.try_push(l).map_err(memory)?;
                console.say("setup: done\r\n");
                // the setup session has done its one thing and is gone; the new user's session starts
                return Ok(Some((profiles.len() - 1, false)));
            }
        }
        Step::Login => {
            let name = console.line("login: ", false)?;
            if name.is_empty() {
                return Ok(None);
            }
            if name == "!reset" {
                if authd.ask("reset-allowed").map_err(memory)?.bytes() != b"ok" {
                    console.say(
                        "recovery refused: it needs the console's recovery request at boot\r\n",
                    );
                    return Ok(None);
                }
                let who = console.line("reset which user: ", false)?;
                let pw = console.line("new password: ", true)?;
                let ok = find(profiles, &who).is_some()
                    && authd.set(&who, &pw).map_err(memory)?.bytes() == b"ok";
                console.say(if ok {
                    "credential reset\r\n"
                } else {
                    "reset failed\r\n"
                });
                return Ok(None);
            }
            let pw = console.line("password: ", true)?;
            let known = find(profiles, &name);
            let mut req = FString::new();
            try_format!(&mut req, "check {name} {pw}").map_err(memory)?;
            if authd.ask(&req).map_err(memory)?.bytes() == b"ok" {
                if let Some(i) = known {
                    rt::println!("sessiond: login: {name}");
                    return Ok(Some((i, false)));
                }
            }
            console.say("login incorrect\r\n");
            Ok(None)
        }
    }
}

/// What `auth::boot`'s plan comes to here.
#[derive(Clone, Copy)]
enum Step {
    /// The profile at this index, without asking.
    Autologin(usize),
    Setup,
    Login,
    Locked,
}

/// The boot policy's facts now, and its plan.
fn plan(
    authd: &Authd,
    profiles: &FVec<Loaded>,
    autologin_enabled: bool,
    recovery: bool,
) -> Result<Step, NoMemory> {
    let names = FVec::try_collect(profiles.iter().map(|l| l.profile.name.as_str()))?;
    let auto = match profile::pick_autologin(profiles.iter().map(|l| &l.profile)) {
        Ok(p) => p.map(|p| p.name.as_str()),
        Err(_) => None,
    };
    let decided = auth::boot::decide(&auth::boot::Facts {
        profiles: &names,
        autologin_profile: auto,
        autologin_enabled,
        credentials: authd.count()?,
        recovery_requested: recovery,
    });
    Ok(match decided {
        auth::boot::Plan::Autologin(n) => match names.iter().position(|&x| x == n) {
            Some(i) => Step::Autologin(i),
            None => Step::Locked,
        },
        auth::boot::Plan::Setup => Step::Setup,
        auth::boot::Plan::Login | auth::boot::Plan::LoginWithRecovery => Step::Login,
        auth::boot::Plan::Locked => Step::Locked,
    })
}

/// Decide who gets a session now (the boot policy of `auth::boot`), prompting as the plan says: the profile's index, and whether it was logged in
/// without asking. `Err` is an exit code.
pub fn choose_profile(
    console: &mut Login,
    authd: &Authd,
    profiles: &mut FVec<Loaded>,
    autologin_enabled: bool,
    recovery: bool,
) -> Result<(usize, bool), i32> {
    loop {
        let step = match plan(authd, profiles, autologin_enabled, recovery) {
            Ok(p) => p,
            // (nothing was asked: the next try waits for Enter)
            Err(NoMemory) => {
                console.refused(true)?;
                continue;
            }
        };
        if matches!(step, Step::Locked) {
            rt::sys::debug_write(b"sessiond: profiles exist but nobody can log in\n");
            return Err(45);
        }
        match prompt(console, authd, profiles, step) {
            Ok(Some(who)) => return Ok(who),
            Ok(None) => {}
            Err(LineError::Gone) => return Err(end_of_lines(ReadEnd::Gone)),
            Err(LineError::Failed(s)) => return Err(end_of_lines(ReadEnd::Failed(s))),
            Err(LineError::Exit(code)) => return Err(code),
            // (the next round prompts, and so waits for the user)
            Err(LineError::Memory) => console.refused(false)?,
        }
    }
}

/// The key of the process server's connection on the session's port (beside the services' numbers).
const KEY_ORPHANS: u64 = 10;

/// What the process server has said: each child of this process's that has ended and waits to be reaped is (the programs that outlived
/// the one that started them).
fn reap_orphans(pidd: u64, asked: &rt::pid::Asked) {
    // (an ask refused for room is made again at the next word of the server's)
    let _ = rt::pid::take(pidd, asked, &mut |p| {
        if let rt::pid::Push::Exited {
            child,
            released: false,
            koid,
            ..
        } = p
        {
            rt::pid::reap(pidd, child, koid);
        }
    });
}
