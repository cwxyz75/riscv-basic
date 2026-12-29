//! `init`: the kernel's first process. It starts `memd` and the session manager (`sessiond`), gives the latter handles to the root job, the root
//! resource, the boot image and the serial line, and waits for it (T128). Its test aids are a program of their own, `init/src/bin/initdemo.rs`.
//!
//! **Allocations** (FA9, OD422): all of it is start-up, and a refusal aborts; the programs it starts are streamed from the boot image's VMO.
#![no_std]
#![no_main]

use falloc::OrAbort;
use proto::startup::Role;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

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
fn start_memd(entries: &[proto::bootimg::Entry], image_vmo: u64, services: u64) -> Option<u64> {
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
    let p = bin
        .spawn_in(&bytes, &[res, ctl_theirs, att_memd], services)
        .ok()?;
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

/// Start the session manager and wait for it (T128). `init` keeps the kernel's first-process authority and gives `sessiond`
/// handles to the root job, the root resource, the boot image and the serial line, and nothing else: it never holds a profile
/// text, a password or a verifier. `sessiond` ends the system by exiting 0 (a `halt`); any other code is a failure.
fn run_sessiond(serial: u64, image_vmo: u64, recovery: bool) -> i32 {
    use rt::abi::rights::Rights;
    use rt::sys;
    // the table is at the start of the image; the program is read from its extent
    let total = sys::vmo_size(image_vmo);
    if total.status != 0 {
        return 4;
    }
    let Some(table) = rt::spawn::boot_entries(image_vmo) else {
        return 5;
    };
    let Some(entries) = table.entries() else {
        return 5;
    };
    let Some(e) = entries.iter().find(|e| e.name == b"bin/sessiond") else {
        return 50;
    };
    let bin = rt::spawn::ImageRef {
        vmo: image_vmo,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    };
    let job = rt::roots::job();
    let res = rt::roots::resource();
    if job.status != 0 || res.status != 0 {
        return 51;
    }
    let dup = |h: u64| {
        let d = sys::handle_duplicate(h, Rights::SAME.0);
        (d.status == 0).then_some(d.a1 as u64)
    };
    let (Some(image), Some(ser), Some(j), Some(r)) = (
        dup(image_vmo),
        dup(serial),
        dup(job.a1 as u64),
        dup(res.a1 as u64),
    ) else {
        return 52;
    };
    // The root services (the session manager and the authentication service it starts, and `memd`) run in a job of their own (T294), with no limit
    // of its own (OD406, OD409): they are bounded by the machine, like every service, and what a session's users may hold is its profile's quota on
    // the session's `apps` job. (Each session's job is made under the root, not under this one.)
    let services = sys::job_create(job.a1 as u64, &sys::NO_LIMITS);
    if services.status != 0 {
        return 56;
    }
    // The memory policy (T322): `memd`, in the same job, before the session manager. `init` holds its control channel, the only one that may mark a job
    // `oom: kill`, and gives the session manager the attach channel. A machine whose `memd` does not start runs with no memory policy.
    let memd_attach = start_memd(&entries, image_vmo, services.a1 as u64);
    let roles = [
        (Role::BootImage, 0),
        (Role::Serial, 1),
        (Role::Job, 2),
        (Role::Resource, 3),
        (Role::MemdAttach, 4),
    ];
    let n = if memd_attach.is_some() { 5 } else { 4 };
    let startup = proto::startup::Startup::with(
        &[b"sessiond"],
        if recovery { &[b"RECOVERY=1"] } else { &[] },
        &[],
        &roles[..n],
    )
    .or_abort("sessiond's startup message");
    let Ok(bytes) = startup.encode_inline() else {
        return 53;
    };
    let handles = [image, ser, j, r, memd_attach.unwrap_or(0)];
    let spawned = bin.spawn_in(&bytes, &handles[..n], services.a1 as u64);
    sys::handle_close(services.a1 as u64);
    let Ok(p) = spawned else {
        return 54;
    };
    let w = sys::object_wait(p, rt::abi::signals::TERMINATED, u64::MAX);
    if w.status != 0 {
        return 55;
    }
    sys::process_exit_code(p).a1 as i64 as i32
}
