//! `init`: the kernel's first process. It starts the process server (`pidd`, SGN6), `memd` and the session manager (`sessiond`), gives the
//! latter handles to the job the sessions are made under, the root resource, the boot image and the serial line, and waits for it (T128). If
//! `pidd` dies its table cannot be rebuilt: `init` ends the sessions and the services and starts them again. Its test aids are a program of their own, `init/src/bin/initdemo.rs`.
//!
//! **Allocations** (FA9, OD422): all of it is start-up, and a refusal aborts; the programs it starts are streamed from the boot image's VMO.
#![no_std]
#![no_main]

use falloc::OrAbort;
use proto::startup::Role;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

/// The most times the process server is started.
const PIDD_STARTS: u32 = 3;

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(serial), Some(image_vmo)) = (env.handle(Role::Serial), env.handle(Role::BootImage))
    else {
        return 3;
    };
    // (AC1: the kernel started `init` with the root job and the root resource in its startup message; no call makes them)
    rt::roots::take_from(&env);
    // (`init` reads only the image's table; the programs are streamed from the image's VMO)
    let recovery = env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"recovery");
    run_sessiond(serial, image_vmo, recovery)
}

/// Start `memd` (T322) in the root services' job `services`: the root resource (for the pressure object), the control channel `init` keeps and the attach
/// channel it returns the other end of. `init`'s manifest (`etc/boot`) decides whether `memd` honours the jobs a session offers for marking: a line
/// `oom=kill:programs` makes it end the programs of a session when memory is critical (a development image's choice: the default marks nothing, so no job is
/// ever ended and a commit that does not fit is refused, as in NT). `None` if `memd` could not be started.
fn start_memd(
    entries: &[proto::bootimg::Entry],
    image_vmo: u64,
    services: u64,
    pidd: u64,
) -> Option<u64> {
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
    let bytes = startup.encode_inline().ok()?;
    let handles = [res, ctl_theirs, att_memd];
    let p = spawn_registered(pidd, bin, b"memd", &bytes, &handles, false, services)?;
    sys::handle_close(p);
    // the policy first, and its answer, so that it is in force before any session opens its scope
    let flags = if honor { proto::memd::HONOR_OFFERS } else { 0 };
    if !proto::memd::encode_request(1, proto::memd::OP_POLICY, &[flags]).is_ok_and(|req| {
        sys::channel_write(ctl_mine, req.as_ptr(), req.len(), core::ptr::null(), 0).status == 0
    }) {
        return None;
    }
    let w = sys::object_wait(
        ctl_mine,
        rt::abi::signals::READABLE,
        sys::clock_get() + 3000,
    );
    if w.status != 0 {
        return None;
    }
    let mut buf = [0u8; 32];
    sys::channel_read(
        ctl_mine,
        buf.as_mut_ptr(),
        buf.len(),
        core::ptr::null_mut(),
        0,
    );
    // (`ctl_mine` stays open for the life of `init`: memd's control connection ends with it)
    Some(att_sessiond)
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
    let mut r = rt::pid::reserve(pidd, proto::pid::reserve::AUTOREAP).ok()?;
    let mut hs = falloc::FVec::try_from_slice(handles).ok()?;
    if connected {
        hs.try_reserve(1).ok()?;
        hs.try_push(r.take_conn()).ok()?;
    }
    let gate = rt::pid::Gate::new(pidd, r.take_token(), rt::pid::name_strings(name, job), 0);
    bin.spawn_gated(bytes, &hs, job, gate).ok()
}

/// Start the session manager and wait for it (T128). `init` keeps the kernel's first-process authority and gives `sessiond`
/// handles to the root job, the root resource, the boot image and the serial line, and nothing else: it never holds a profile
/// text, a password or a verifier. `sessiond` ends the system by exiting 0 (a `halt`); any other code is a failure.
fn run_sessiond(serial: u64, image_vmo: u64, recovery: bool) -> i32 {
    // (a process server that dies takes the sessions with it, and they start again: a few times, not for ever)
    for _ in 0..PIDD_STARTS {
        if let Some(code) = run_once(serial, image_vmo, recovery) {
            return code;
        }
        rt::sys::debug_write(b"init: pidd ended: the sessions and the services start again\n");
    }
    57
}

/// One life of the services: `None` when `pidd` ended under them.
fn run_once(serial: u64, image_vmo: u64, recovery: bool) -> Option<i32> {
    use rt::abi::rights::Rights;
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
    let Some(e) = entries.iter().find(|e| e.name == b"bin/sessiond") else {
        return Some(50);
    };
    let bin = rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    };
    let job = rt::roots::job();
    let res = rt::roots::resource();
    if job.status != 0 || res.status != 0 {
        return Some(51);
    }
    let dup = |h: u64| {
        let d = sys::handle_duplicate(h, Rights::SAME.0);
        (d.status == 0).then_some(d.a1 as u64)
    };
    let (Some(image), Some(ser), Some(r)) = (dup(image_vmo), dup(serial), dup(res.a1 as u64))
    else {
        return Some(52);
    };
    // The root services (the session manager and the authentication service it starts, and `memd`) run in a job of their own (T294), with no limit
    // of its own (OD406, OD409): they are bounded by the machine, like every service, and what a session's users may hold is its profile's quota on
    // the session's `apps` job. (Each session's job is made under the `sessions` job below, not under this one.)
    let services = sys::job_create(job.a1 as u64, &sys::NO_LIMITS);
    if services.status != 0 {
        return Some(56);
    }
    // The process server (SGN6), before anything that has a PID. Its root connection is `init`'s.
    let Some(e) = entries.iter().find(|e| e.name == b"bin/pidd") else {
        return Some(58);
    };
    let pidd_bin = rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    };
    let Ok((pidd_proc, pidd)) = rt::pid::start_server(pidd_bin, services.a1 as u64) else {
        return Some(59);
    };
    // The sessions' jobs are made under one of their own, so that they can all be ended together.
    let sessions = sys::job_create(job.a1 as u64, &sys::NO_LIMITS);
    if sessions.status != 0 {
        return Some(56);
    }
    let sessions = sessions.a1 as u64;
    let Some(j) = dup(sessions) else {
        return Some(52);
    };
    // The memory policy (T322): `memd`, in the services' job, before the session manager. `init` holds its control channel, the only one that may mark
    // a job `oom: kill`, and gives the session manager the attach channel. A machine whose `memd` does not start runs with no memory policy.
    let memd_attach = start_memd(&entries, image_vmo, services.a1 as u64, pidd);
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
    let Ok(bytes) = startup.encode_inline() else {
        return Some(53);
    };
    let handles = [image, ser, j, r, memd_attach.unwrap_or(0)];
    let spawned = spawn_registered(
        pidd,
        bin,
        b"sessiond",
        &bytes,
        &handles[..n],
        true,
        services.a1 as u64,
    );
    let Some(p) = spawned else {
        return Some(54);
    };
    let port = sys::port_create();
    let port = (port.status == 0).then_some(port.a1 as u64);
    let watched = port.is_some_and(|port| {
        sys::port_bind(port, p, rt::abi::signals::TERMINATED, 1).status == 0
            && sys::port_bind(port, pidd_proc, rt::abi::signals::TERMINATED, 2).status == 0
    });
    if !watched || sys::port_wait(port.unwrap_or(0), u64::MAX).status != 0 {
        return Some(55);
    }
    // (a session manager that ended because the process server did is not the one that ended)
    if sys::process_exit_code(pidd_proc).status == 0 {
        sys::job_kill(sessions, -1);
        sys::job_kill(services.a1 as u64, -1);
        // (the kill is under way when the call returns: nothing is started again beside what has not yet gone, which may hold the
        // disk or the serial line)
        for job in [sessions, services.a1 as u64] {
            let _ = sys::object_wait(job, rt::abi::signals::NO_PROCESSES, u64::MAX);
        }
        let held = [
            p,
            pidd_proc,
            pidd,
            sessions,
            services.a1 as u64,
            port.unwrap_or(0),
        ];
        for h in held {
            sys::handle_close(h);
        }
        return None;
    }
    Some(sys::process_exit_code(p).a1 as i64 as i32)
}
