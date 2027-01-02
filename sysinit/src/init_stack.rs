//! What `init` starts and supervises: the process server (`pidd`, SGN6), `memd` and the session manager (`sessiond`), and their restart when `pidd`
//! dies (OD476). `init` is this alone; `initdemo` compiles it too (by `#[path]`, as it does `session.rs`), so that the restart can be tried on a
//! machine with a process server that is made to die. Both must have taken the root job and resource (`rt::roots::take_from`).

use falloc::{OrAbort, Reserved};
use proto::startup::Role;

/// The most times the process server is started.
const PIDD_STARTS: u32 = 3;

/// A test's hand on the supervision (`initdemo`'s; `init`'s does nothing).
pub trait Aid {
    /// When [`Aid::look`] is next to be called (`u64::MAX`: never).
    fn wake(&mut self) -> u64 {
        u64::MAX
    }
    /// `pidd` is `init`'s connection to the process server and `pidd_proc` its process.
    fn look(&mut self, pidd: u64, pidd_proc: u64) {
        let _ = (pidd, pidd_proc);
    }
}

/// Start `memd` (T322) in the root services' job `services`: the root resource (for the pressure object), the control channel `init` keeps and the attach
/// channel (returned second) it returns the other end of. `init`'s manifest (`etc/boot`) decides whether `memd` honours the jobs a session offers for marking: a line
/// `oom=kill:programs` makes it end the programs of a session when memory is critical (a development image's choice: the default marks nothing, so no job is
/// ever ended and a commit that does not fit is refused, as in NT). `None` if `memd` could not be started.
fn start_memd(
    entries: &[proto::bootimg::Entry],
    image_vmo: u64,
    services: u64,
    pidd: u64,
) -> Option<(u64, u64)> {
    use rt::sys;
    let entry = |name: &[u8]| -> Option<rt::spawn::ImageRef> {
        let e = entries.iter().find(|e| e.name == name)?;
        Some(rt::spawn::ImageRef {
            vmo: image_vmo,
            offset: u64::from(e.offset),
            len: u64::from(e.size),
        })
    };
    // (KLIM4: the program is streamed from the boot image's VMO as it is spawned; only the manifest is read whole)
    let bin = entry(b"bin/memd")?;
    let manifest = entry(b"etc/boot")
        .and_then(|r| r.bytes())
        .unwrap_or_default();
    let honor = core::str::from_utf8(&manifest)
        .unwrap_or("")
        .lines()
        .any(|l| l.trim() == "oom=kill:programs");
    let res = rt::roots::resource();
    if res.status != 0 {
        return None;
    }
    let res = res.a1 as u64;
    let ctl = sys::channel_create();
    let att = sys::channel_create();
    if ctl.status != 0 || att.status != 0 {
        sys::handle_close(res);
        for c in [&ctl, &att] {
            if c.status == 0 {
                sys::handle_close(c.a1 as u64);
                sys::handle_close(c.a2 as u64);
            }
        }
        return None;
    }
    let (ctl_mine, ctl_theirs) = (ctl.a1 as u64, ctl.a2 as u64);
    let (att_memd, att_sessiond) = (att.a1 as u64, att.a2 as u64);
    let startup = proto::startup::Startup::with(
        &[b"memd"],
        &[],
        &[],
        &[
            (Role::Resource, 0),
            (Role::MemdControl, 1),
            (Role::MemdAttach, 2),
        ],
    )
    .or_abort("startup message");
    // (the two ends kept are closed on any refusal from here)
    let refuse = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
        None
    };
    let Ok(bytes) = startup.encode_inline() else {
        return refuse(&[res, ctl_mine, ctl_theirs, att_memd, att_sessiond]);
    };
    let handles = [res, ctl_theirs, att_memd];
    let Some(p) = spawn_registered(pidd, bin, b"memd", &bytes, &handles, false, services) else {
        return refuse(&[ctl_mine, att_sessiond]);
    };
    sys::handle_close(p);
    // the policy first, and its answer, so that it is in force before any session opens its scope
    let flags = if honor { proto::memd::HONOR_OFFERS } else { 0 };
    if !proto::memd::encode_request(1, proto::memd::OP_POLICY, &[flags]).is_ok_and(|req| {
        sys::channel_write(ctl_mine, req.as_ptr(), req.len(), core::ptr::null(), 0).status == 0
    }) {
        return refuse(&[ctl_mine, att_sessiond]);
    }
    let w = sys::object_wait(
        ctl_mine,
        rt::abi::signals::READABLE,
        sys::clock_get() + 3000,
    );
    if w.status != 0 {
        return refuse(&[ctl_mine, att_sessiond]);
    }
    let mut buf = [0u8; 32];
    sys::channel_read(
        ctl_mine,
        buf.as_mut_ptr(),
        buf.len(),
        core::ptr::null_mut(),
        0,
    );
    // (`ctl_mine` stays open as long as this `memd` does: its control connection ends with it)
    Some((att_sessiond, ctl_mine))
}

/// Start a service of `init`'s own, outside any session: registered with the process server in the root scope before it starts. `bytes` is its
/// startup message and `handles` are its handles; with `connected`, its connection to `pidd` follows them (the message names it
/// `Role::Process` at that index), else the connection is not kept.
fn spawn_registered(
    pidd: u64,
    bin: rt::spawn::ImageRef,
    name: &[u8],
    bytes: &[u8],
    handles: &[u64],
    connected: bool,
    job: u64,
) -> Option<u64> {
    // (the handles are consumed, whatever comes of it)
    let refuse = |hs: &[u64]| {
        for &h in hs {
            rt::sys::handle_close(h);
        }
        None
    };
    let Ok(mut r) = rt::pid::reserve(pidd, proto::pid::reserve::AUTOREAP) else {
        return refuse(handles);
    };
    let mut hs = falloc::FVec::new();
    if hs
        .try_reserve(handles.len() + 1)
        .and_then(|()| hs.try_extend_from_slice(handles))
        .is_err()
    {
        return refuse(handles);
    }
    if connected {
        hs.try_push(r.take_conn()).reserved();
    }
    let gate = rt::pid::Gate::new(pidd, r.take_token(), rt::pid::name_strings(name, job), 0);
    bin.spawn_gated(bytes, &hs, job, gate).ok()
}

/// Start the session manager and wait for it (T128). `init` keeps the kernel's first-process authority and gives `sessiond`
/// handles to the job the sessions are made under, the root resource, the boot image and the serial line, and nothing else: it never holds a profile
/// text, a password or a verifier. `sessiond` ends the system by exiting 0 (a `halt`); any other code is a failure.
pub fn run_sessiond(serial: u64, image_vmo: u64, recovery: bool, aid: &mut impl Aid) -> i32 {
    // (a process server that dies takes the sessions with it, and they start again: a few times, not for ever)
    for _ in 0..PIDD_STARTS {
        if let Some(code) = run_once(serial, image_vmo, recovery, aid) {
            return code;
        }
        rt::sys::debug_write(b"init: pidd ended: the sessions and the services start again\n");
    }
    57
}

/// What one life of the services holds, all of it let go before the next.
struct Life {
    /// The root services' job: `pidd`, `memd`, `sessiond` and what it starts outside sessions.
    services: u64,
    /// The job every session's job is made under, so that they can all be ended together.
    sessions: u64,
    /// `init`'s connection to the process server, and its process.
    pidd: u64,
    pidd_proc: u64,
    /// The session manager's process, `memd`'s control channel and the port the two processes are watched on (0: not made).
    sessiond: u64,
    memd_ctl: u64,
    port: u64,
}

impl Life {
    /// Whether the process server has ended, or is ending: then its connections are closed, which is what a program that noticed saw first, so it is
    /// asked (a server that lives answers), and its end is waited for.
    fn pidd_gone(&self) -> bool {
        use rt::sys;
        if sys::process_exit_code(self.pidd_proc).status == 0 {
            return true;
        }
        if rt::pid::hello(self.pidd) != Err(rt::abi::status::Status::PeerClosed.code()) {
            return false;
        }
        let _ = sys::object_wait(self.pidd_proc, rt::abi::signals::TERMINATED, u64::MAX);
        true
    }

    /// End every session and service, and let go of what this life held.
    fn end(self) {
        use rt::sys;
        sys::job_kill(self.sessions, -1);
        sys::job_kill(self.services, -1);
        // (the kill is under way when the call returns: nothing is started again beside what has not yet gone, which may hold the
        // disk or the serial line)
        for job in [self.sessions, self.services] {
            let _ = sys::object_wait(job, rt::abi::signals::NO_PROCESSES, u64::MAX);
        }
        for h in [
            self.sessiond,
            self.memd_ctl,
            self.port,
            self.pidd,
            self.pidd_proc,
            self.sessions,
            self.services,
        ] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
}

/// One life of the services: `None` when `pidd` ended under them.
fn run_once(serial: u64, image_vmo: u64, recovery: bool, aid: &mut impl Aid) -> Option<i32> {
    use rt::sys;
    // the table is at the start of the image; the program is read from its extent
    let total = sys::vmo_size(image_vmo);
    if total.status != 0 {
        return Some(4);
    }
    let Some(table) = rt::spawn::boot_entries(image_vmo) else {
        return Some(5);
    };
    let Some(entries) = table.entries() else {
        return Some(5);
    };
    let job = rt::roots::job();
    if job.status != 0 {
        return Some(51);
    }
    let job = job.a1 as u64;
    // The root services (the session manager and the authentication service it starts, and `memd`) run in a job of their own (T294), with no limit
    // of its own (OD406, OD409): they are bounded by the machine, like every service, and what a session's users may hold is its profile's quota on
    // the session's `apps` job. (Each session's job is made under the `sessions` job, not under this one.)
    let services = sys::job_create(job, &sys::NO_LIMITS);
    let sessions = sys::job_create(job, &sys::NO_LIMITS);
    sys::handle_close(job);
    if services.status != 0 || sessions.status != 0 {
        return Some(56);
    }
    let (services, sessions) = (services.a1 as u64, sessions.a1 as u64);
    // The process server (SGN6), before anything that has a PID. Its root connection is `init`'s.
    let Some(e) = entries.iter().find(|e| e.name == b"bin/pidd") else {
        return Some(58);
    };
    let pidd_bin = rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    };
    let Ok((pidd_proc, pidd)) = rt::pid::start_server(pidd_bin, services) else {
        return Some(59);
    };
    let mut life = Life {
        services,
        sessions,
        pidd,
        pidd_proc,
        sessiond: 0,
        memd_ctl: 0,
        port: 0,
    };
    let code = serve(&mut life, serial, image_vmo, &entries, recovery, aid);
    // (whatever went wrong, or ended, with the process server gone it starts again)
    if !life.pidd_gone() {
        return Some(code);
    }
    life.end();
    None
}

/// Start the services of one life and wait for the session manager or the process server to end: the system's exit code, should it be the former.
fn serve(
    life: &mut Life,
    serial: u64,
    image_vmo: u64,
    entries: &[proto::bootimg::Entry],
    recovery: bool,
    aid: &mut impl Aid,
) -> i32 {
    use rt::abi::rights::Rights;
    use rt::sys;
    let Some(e) = entries.iter().find(|e| e.name == b"bin/sessiond") else {
        return 50;
    };
    let bin = rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    };
    let res = rt::roots::resource();
    if res.status != 0 {
        return 51;
    }
    let dup = |h: u64| {
        let d = sys::handle_duplicate(h, Rights::SAME.0);
        (d.status == 0).then_some(d.a1 as u64)
    };
    // (`res` is given away: the session manager has the only other use of it)
    let r = res.a1 as u64;
    let close = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    let (image, ser, j) = (dup(image_vmo), dup(serial), dup(life.sessions));
    let (Some(image), Some(ser), Some(j)) = (image, ser, j) else {
        for h in [image, ser, j, Some(r)].into_iter().flatten() {
            sys::handle_close(h);
        }
        return 52;
    };
    // The memory policy (T322): `memd`, in the services' job, before the session manager. `init` holds its control channel, the only one that may mark
    // a job `oom: kill`, and gives the session manager the attach channel. A machine whose `memd` does not start runs with no memory policy.
    let memd = start_memd(entries, image_vmo, life.services, life.pidd);
    life.memd_ctl = memd.map_or(0, |(_, ctl)| ctl);
    let memd_attach = memd.map(|(att, _)| att);
    let mut roles = [
        (Role::BootImage, 0),
        (Role::Serial, 1),
        (Role::Job, 2),
        (Role::Resource, 3),
        (Role::MemdAttach, 4),
        (Role::Process, 5),
    ];
    // (the connection to `pidd` follows the handles given: without `memd` it is at `MemdAttach`'s place)
    if memd_attach.is_none() {
        roles[4] = (Role::Process, 4);
    }
    let n = if memd_attach.is_some() { 5 } else { 4 };
    let startup = proto::startup::Startup::with(
        &[b"sessiond"],
        if recovery { &[b"RECOVERY=1"] } else { &[] },
        &[],
        &roles[..n + 1],
    )
    .or_abort("sessiond's startup message");
    let handles = [image, ser, j, r, memd_attach.unwrap_or(0)];
    let Ok(bytes) = startup.encode_inline() else {
        close(&handles[..n]);
        return 53;
    };
    let spawned = spawn_registered(
        life.pidd,
        bin,
        b"sessiond",
        &bytes,
        &handles[..n],
        true,
        life.services,
    );
    let Some(p) = spawned else {
        return 54;
    };
    life.sessiond = p;
    let port = sys::port_create();
    if port.status != 0 {
        return 55;
    }
    let port = port.a1 as u64;
    life.port = port;
    if sys::port_bind(port, p, rt::abi::signals::TERMINATED, 1).status != 0
        || sys::port_bind(port, life.pidd_proc, rt::abi::signals::TERMINATED, 2).status != 0
    {
        return 55;
    }
    loop {
        // (not a refusal for room: the wait cannot be refused (WN3))
        let waited = sys::port_wait(port, aid.wake()).status;
        if waited == 0 {
            break;
        }
        if waited != rt::abi::status::Status::TimedOut.code() {
            return 55;
        }
        aid.look(life.pidd, life.pidd_proc);
    }
    sys::process_exit_code(p).a1 as i64 as i32
}
