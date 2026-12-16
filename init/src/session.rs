//! The session manager's code (UV5, UV5a, UV7; T128): profiles, the stack of services one session is made of, the login
//! prompts and the boot policy. It is compiled into `sessiond` (which runs it in production) and into `init` (whose test aids,
//! enabled by the `repl` argument, build sessions themselves). Nothing here uses authority only `init` has: what it needs from
//! the kernel's first process comes in as [`Powers`].
#![allow(dead_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use proto::startup::Role;
use rt::io;

/// A named entry of the boot image.
pub fn image_entry<'a>(
    img: &'a [u8],
    entries: &[proto::bootimg::Entry],
    name: &[u8],
) -> Option<&'a [u8]> {
    let e = entries.iter().find(|e| e.name == name)?;
    img.get(e.offset as usize..(e.offset + e.size) as usize)
}

/// A profile as read from the image, with its text (the shell is given it to read its own grants).
#[derive(Clone)]
pub struct Loaded {
    pub profile: profile::Profile,
    pub text: String,
}

/// Every profile in the boot image's `etc/profiles/` (a profile that does not parse is skipped, and said so).
pub fn load_profiles(img: &[u8], entries: &[proto::bootimg::Entry]) -> Vec<Loaded> {
    let mut out = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.name.starts_with(b"etc/profiles/") && e.name.ends_with(b".json"))
    {
        let Some(bytes) = image_entry(img, entries, &e.name) else {
            continue;
        };
        let text = String::from_utf8_lossy(bytes).into_owned();
        match profile::Profile::parse(&text) {
            Ok(p) => out.push(Loaded { profile: p, text }),
            Err(err) => {
                rt::sys::debug_write(
                    alloc::format!("sessiond: {}: {err}\n", String::from_utf8_lossy(&e.name))
                        .as_bytes(),
                );
            }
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
}

/// What the shell's own account on memfsd may use (OD191): see where it is made. The shell holds a handful of connections and
/// transiently a few more (the image it reads to start a program, a directory it makes). No file-bytes limit of its own (OD197): its
/// sibling, the programs' account, is limited to 6 MiB so the shell always has the rest of the pool.
const SHELL_ACCOUNT: svc::Limits = svc::Limits {
    conns: 40,
    held_bytes: 256 * 1024,
    inflight: 16,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

/// The account all the programs' accounts are made under: 150 of the server's 200 connections, so that the two accounts together
/// fit its pool, 16 requests in flight, 1 MiB of held replies (of 2 MiB), and 6 MiB of file bytes (of the server's 8 MiB pool, OD197): all
/// the programs together can never take the room the shell needs for its own files.
const PROGRAMS_ACCOUNT: svc::Limits = svc::Limits {
    conns: 150,
    held_bytes: 1024 * 1024,
    inflight: 16,
    stream_bytes: 0,
    file_bytes: 6 * 1024 * 1024,
};

/// The handles the session holds for its shell until the shell is started: an error that ends the start closes what is left in
/// it (a connection to memfsd or a channel left open would keep the server and the account behind it alive).
struct Pending(Vec<u64>);

impl Drop for Pending {
    fn drop(&mut self) {
        for &h in &self.0 {
            rt::sys::handle_close(h);
        }
    }
}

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
}

/// The request ids of the session manager's calls on the attach channel (one at a time: they are made in turn).
static ATTACH_TXID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// Open this session's scope at `memd` (T322): its listener (the registry publishes `/svc/memd` with it), its job (for the figures the session's `/proc`
/// and `free` show) and the job it offers for marking (`init`'s manifest policy decides whether `memd` honours it). Returns the listener's other end,
/// and a connection to `memd` for `procd`. `None` with no `memd`, or if it refuses.
fn open_scope(attach: u64, session: u64, apps: u64) -> Option<(u64, u64)> {
    use proto::memd as pm;
    use rt::abi::rights::Rights;
    use rt::sys;
    let dup = |h: u64, r: u32| {
        let d = sys::handle_duplicate(h, r);
        (d.status == 0).then_some(d.a1 as u64)
    };
    let c = sys::channel_create();
    if c.status != 0 {
        return None;
    }
    let (l_mine, l_theirs) = (c.a1 as u64, c.a2 as u64);
    let hs = [
        Some(l_mine),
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
    if hs.iter().any(Option::is_none) {
        for h in hs.into_iter().flatten() {
            sys::handle_close(h);
        }
        sys::handle_close(l_theirs);
        return None;
    }
    let hs = hs.map(|h| h.unwrap_or(0));
    let txid = ATTACH_TXID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let req = pm::encode_request(txid, pm::OP_SCOPE, &[1]);
    // (the handles go with the request; a failed call leaves them with this one)
    if sys::channel_write(attach, req.as_ptr(), req.len(), hs.as_ptr(), hs.len()).status != 0 {
        for h in hs {
            sys::handle_close(h);
        }
        sys::handle_close(l_theirs);
        return None;
    }
    let until = sys::clock_get() + 2000;
    let mut ok = false;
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
                ok = rep.status == pm::status::OK;
                break;
            }
        }
    }
    if !ok {
        sys::handle_close(l_theirs);
        return None;
    }
    // the connection for `procd`: an open forwarded the way the registry forwards one
    let c = sys::channel_create();
    if c.status != 0 {
        sys::handle_close(l_theirs);
        return None;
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
    let sent = open.as_ref().is_ok_and(|open| {
        sys::channel_write(l_theirs, open.as_ptr(), open.len(), [c_theirs].as_ptr(), 1).status == 0
    });
    if !sent {
        sys::handle_close(c_theirs);
        sys::handle_close(c_mine);
        sys::handle_close(l_theirs);
        return None;
    }
    Some((l_theirs, c_mine))
}

pub fn start_stack(
    powers: &Powers,
    term: Term,
    image_vmo: u64,
    img: &[u8],
    entries: &[proto::bootimg::Entry],
    who: &Loaded,
) -> Result<Stack, i32> {
    use proto::startup::Startup;
    use rt::abi::rights::Rights;
    use rt::sys;
    let chan = || -> Result<(u64, u64), i32> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(30);
        }
        Ok((c.a1 as u64, c.a2 as u64))
    };
    // The session's job, and under it the job the launcher makes every program's job in (S4.5).
    // Limits are generous for the services and bounded for programs: all together at most 64 MiB
    // of memory, 32 processes, 64 threads, 4000 objects and 1.5 MiB of queued IPC data; programs
    // all together at most 16 processes, 32 MiB, 1000 objects and 768 KiB queued.
    let root = sys::handle_duplicate(powers.root_job, Rights::SAME.0);
    if root.status != 0 {
        return Err(38);
    }
    let root = root.a1 as u64;
    let session = sys::job_create(root, &[32, 64, 49152, 40, 4000, 1536 * 1024, 0, u64::MAX]);
    sys::handle_close(root);
    if session.status != 0 {
        return Err(38);
    }
    let session = session.a1 as u64;
    // Policy (SCHED-SMP-SPEC 4.9): a session's programs stay in the normal band (at most 31) and have no real-time budget.
    // (`apps` below starts with these values, and the launcher lowers each program's job to 20.)
    let _ = sys::job_set_sched(session, 31, 0, 1024);
    // (a profile's quota can only lower what programs may have)
    let (app_procs, app_pages) = match &who.profile.quota {
        Some(q) => (q.processes.min(16), (q.memory_mib * 256).min(40960)),
        None => (16, 40960),
    };
    // (kernel bytes of their own, 1 MiB a process: each holds a kernel stack, page tables and records, about 70 KiB at its start (T254), which
    // the derived eighth of a small profile's pages would not cover)
    let apps = sys::job_create(
        session,
        &[
            app_procs,
            32,
            app_pages,
            20,
            1000,
            768 * 1024,
            app_procs << 20,
            u64::MAX,
        ],
    );
    if apps.status != 0 {
        sys::handle_close(session);
        return Err(38);
    }
    let apps = apps.a1 as u64;
    // The file server's own job under the session's, with limits (T294): the file data it keeps for the session's clients (8 MiB at most, with its
    // names and its own heap), is charged to it and bounded, not to the session job at large.
    // (16 MiB of kernel bytes: a small file is a VMO, whose record, object and page-index leaf are about 2.8 KiB, T254; the derived 4 MiB would
    // stop it at about 1400 files, well before its pages)
    let memfsd_job = sys::job_create(
        session,
        &[1, 8, 8192, 0, u64::MAX, u64::MAX, 16 << 20, u64::MAX],
    );
    if memfsd_job.status != 0 {
        sys::handle_close(apps);
        sys::handle_close(session);
        return Err(38);
    }
    let memfsd_job = memfsd_job.a1 as u64;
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
    // the device manager's own job under the session's (made with the volumes, below): no limits of its own, and NONPAGED (the session's other programs are not)
    let devmgr_job = core::cell::Cell::new(None::<u64>);
    let start_env = |name: &[u8],
                     roles: Vec<(Role, u32)>,
                     handles: &[u64],
                     extra: Vec<Vec<u8>>|
     -> Result<u64, i32> {
        let path: Vec<u8> = [&b"bin/"[..], name].concat();
        let Some(image) = image_entry(img, entries, &path) else {
            for &h in handles {
                sys::handle_close(h);
            }
            return Err(31);
        };
        let st = Startup {
            args: alloc::vec![name.to_vec()],
            roles,
            // (the services that log their start-up to the serial line stay quiet in a user's session)
            env: [alloc::vec![b"QUIET=1".to_vec()], extra].concat(),
            ..Startup::default()
        };
        let Ok(bytes) = st.encode_inline() else {
            return Err(32);
        };
        // (the services of a user's session are quiet and its shell is the user's: none holds a debug resource, HD4)
        let job = if name == b"memfsd" {
            memfsd_job
        } else if let (b"devmgr", Some(j)) = (name, devmgr_job.get()) {
            j
        } else {
            session
        };
        rt::spawn::spawn_in_exact(image, &bytes, handles, job).map_err(|e| {
            sys::debug_write(
                alloc::format!(
                    "sessiond: could not start {}: {e:?}\n",
                    String::from_utf8_lossy(name)
                )
                .as_bytes(),
            );
            33
        })
    };
    let start = |name: &[u8], roles: Vec<(Role, u32)>, handles: &[u64]| -> Result<u64, i32> {
        start_env(name, roles, handles, Vec::new())
    };
    // the launcher: its only client is the shell
    let (launch_sh, launch_theirs) = chan()?;
    let mut pending = Pending(alloc::vec![launch_sh]);
    // (the launcher gets the right to make jobs and processes under `apps`, nothing more)
    let apps_for_launcher = sys::handle_duplicate(apps, Rights::MANAGE.0 | Rights::TRANSFER.0);
    // the memory policy (T322): this session's scope at `memd`; the programs' job is offered for `oom: kill`, which `init`'s manifest policy may honour
    let scope = powers
        .memd_attach
        .and_then(|a| open_scope(a, session, apps));
    // (an error that ends the start closes both ends of the scope's connections, so that `memd` drops the scope and its mark)
    if let Some((listener, conn)) = &scope {
        pending.0.push(*listener);
        pending.0.push(*conn);
    }
    sys::handle_close(apps);
    if apps_for_launcher.status != 0 {
        return Err(39);
    }
    let launcher = start(
        b"launcher",
        alloc::vec![(Role::ServiceLaunch, 0), (Role::Job, 1)],
        &[launch_theirs, apps_for_launcher.a1 as u64],
    )?;
    // the filesystem: init clones one connection for the shell and lets go of the root
    let (fs_mine, fs_theirs) = chan()?;
    let image_dup = sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if image_dup.status != 0 {
        return Err(34);
    }
    let memfsd = start_env(
        b"memfsd",
        alloc::vec![(Role::ServiceFs, 0), (Role::BootImage, 1)],
        &[fs_theirs, image_dup.a1 as u64],
        // the profile's home is `/home` in this session
        alloc::vec![[&b"HOME_SRC="[..], who.profile.home.as_bytes()].concat()],
    );
    // (the process holds its job now; ours is not needed)
    sys::handle_close(memfsd_job);
    let memfsd = memfsd?;
    // The accounts on memfsd (OD191, R-SPEC section 3), two siblings under its pool of 200 connections: one for what the shell holds
    // itself (its root, its working directory, its `/tmp`, a few transient opens), so that nothing a program does can stop the shell
    // from starting the next one; and one the shell mints each program's account from (`Role::FsRoot`), under which all programs
    // together stay. Only the connection used to make them is in the root account, and it is closed here.
    let mut boot_root = rt::fs::Fs::new(fs_mine);
    let mut root = match boot_root.account(
        SHELL_ACCOUNT.conns,
        SHELL_ACCOUNT.inflight,
        SHELL_ACCOUNT.held_bytes,
        SHELL_ACCOUNT.file_bytes_wire(),
        proto::file::rights::ALL,
    ) {
        Ok(r) => r,
        Err(e) => {
            sys::debug_write(
                alloc::format!("sessiond: the shell's account on memfsd failed: {e}\n").as_bytes(),
            );
            boot_root.close();
            return Err(35);
        }
    };
    let programs_root = match boot_root.account(
        PROGRAMS_ACCOUNT.conns,
        PROGRAMS_ACCOUNT.inflight,
        PROGRAMS_ACCOUNT.held_bytes,
        PROGRAMS_ACCOUNT.file_bytes_wire(),
        proto::file::rights::ALL & !proto::file::rights::PUBLISH,
    ) {
        Ok(r) => r,
        Err(e) => {
            sys::debug_write(
                alloc::format!("sessiond: the programs' account on memfsd failed: {e}\n")
                    .as_bytes(),
            );
            root.close();
            boot_root.close();
            return Err(35);
        }
    };
    boot_root.close();
    pending.0.push(programs_root.ch);
    let sh_fs = match root.clone_conn(proto::file::rights::READ | proto::file::rights::ENUMERATE) {
        Ok(f) => f,
        Err(e) => {
            sys::debug_write(
                alloc::format!("sessiond: clone of the root failed: {e}\n").as_bytes(),
            );
            root.close();
            return Err(35); // (`pending` closes `programs_root`)
        }
    };
    pending.0.push(sh_fs.ch);
    // `/tmp`: a writable connection for the shell, which makes each program a private directory in it (UV2)
    let tmp_conn = root.open(
        b"tmp",
        proto::file::flags::DIRECTORY,
        proto::file::rights::READ
            | proto::file::rights::WRITE
            | proto::file::rights::CREATE
            | proto::file::rights::ENUMERATE,
    );
    root.close();
    if let Ok(t) = &tmp_conn {
        pending.0.push(t.ch);
    }
    // `/dev`: the device directory server, one connection for the shell (best effort)
    let dev_conn = (|| -> Option<rt::fs::Fs> {
        let (dev_mine, dev_theirs) = chan().ok()?;
        start(b"devd", alloc::vec![(Role::ServiceFs, 0)], &[dev_theirs]).ok()?;
        let mut d = rt::fs::Fs::new(dev_mine);
        let c = d
            .clone_conn(
                proto::file::rights::READ
                    | proto::file::rights::WRITE
                    | proto::file::rights::ENUMERATE,
            )
            .ok();
        d.close();
        c
    })();
    if let Some(d) = &dev_conn {
        pending.0.push(d.ch);
    }
    // `/proc`: the process directory server (UV6). It gets the session job (to inspect, nothing else) and a control channel on
    // which the shell tells it about the programs it starts; the shell gets one connection to its root.
    let proc_conn = (|| -> Option<(rt::fs::Fs, u64)> {
        let (root_mine, root_theirs) = chan().ok()?;
        let (ctl_mine, ctl_theirs) = chan().ok()?;
        let job = sys::handle_duplicate(session, Rights::INSPECT.0 | Rights::TRANSFER.0);
        if job.status != 0 {
            return None;
        }
        let mut roles = alloc::vec![(Role::ServiceFs, 0), (Role::Job, 1), (Role::ServiceProc, 2)];
        let mut hs = alloc::vec![root_theirs, job.a1 as u64, ctl_theirs];
        if let Some((_, conn)) = &scope {
            roles.push((Role::ServiceMemd, 3));
            hs.push(*conn);
        }
        start(b"procd", roles, &hs).ok()?;
        // (procd has its connection)
        if let Some((_, conn)) = &scope {
            pending.0.retain(|h| h != conn);
        }
        let mut d = rt::fs::Fs::new(root_mine);
        let c = d
            .clone_conn(proto::file::rights::READ | proto::file::rights::ENUMERATE)
            .ok();
        d.close();
        Some((c?, ctl_mine))
    })();
    if let Some((c, ctl)) = &proc_conn {
        pending.0.push(c.ch);
        pending.0.push(*ctl);
    }
    // the console server: the serial line, the terminal socket, the control channel (a session with a terminal socket of its
    // own has none: its shell reads a script from the socket)
    let mut term_init: Option<u64> = None;
    let (consoled, tty_sh, ctl_sh) = match term {
        Term::Serial(serial) | Term::Backend(serial) => {
            let tty = sys::socket_create();
            if tty.status != 0 {
                return Err(36);
            }
            let (tty_console, tty_sh) = (tty.a1 as u64, tty.a2 as u64);
            pending.0.push(tty_sh);
            let (ctl_console, ctl_sh) = chan()?;
            pending.0.push(ctl_sh);
            let serial_dup = sys::handle_duplicate(serial, Rights::SAME.0);
            if serial_dup.status != 0 {
                return Err(37);
            }
            let mut roles =
                alloc::vec![(Role::Serial, 0), (Role::Tty, 1), (Role::ServiceConsole, 2)];
            let mut hs = alloc::vec![serial_dup.a1 as u64, tty_console, ctl_console];
            let mut env = Vec::new();
            if matches!(term, Term::Backend(_)) {
                let (mine, theirs) = chan()?;
                term_init = Some(mine);
                roles.push((Role::ServiceTerm, 3));
                hs.push(theirs);
                env.push(b"DETACHABLE=1".to_vec());
            }
            let consoled = start_env(b"consoled", roles, &hs, env)?;
            (Some(consoled), tty_sh, Some(ctl_sh))
        }
        Term::Socket(h) => (None, h, None),
    };
    // the volumes (FS-SPEC 5d, 5e): the device manager, the registry, the clock and the volume manager, best effort: a machine
    // with no disk, or a service that does not start, leaves the session without volumes and nothing else changed
    let with_volumes = matches!(term, Term::Serial(_) | Term::Backend(_));
    let volumes = (|| -> Option<(rt::fs::Fs, rt::fs::Fs)> {
        if !with_volumes {
            return None;
        }
        let res = sys::handle_duplicate(powers.resource, Rights::SAME.0);
        if res.status != 0 {
            return None;
        }
        let res = res.a1 as u64;
        let dup = |h: u64| {
            let d = sys::handle_duplicate(h, Rights::SAME.0);
            (d.status == 0).then_some(d.a1 as u64)
        };
        let (dm_mine, dm_theirs) = chan().ok()?;
        // the job the manager makes each driver's job under (IOMMU10): a child of the session's, to make jobs in and nothing more
        let drivers = sys::job_create(session, &sys::NO_LIMITS);
        if drivers.status != 0 {
            return None;
        }
        let drivers = drivers.a1 as u64;
        mark_nonpaged(drivers);
        let dj = sys::job_create(session, &sys::NO_LIMITS);
        if dj.status == 0 {
            mark_nonpaged(dj.a1 as u64);
            devmgr_job.set(Some(dj.a1 as u64));
        }
        let for_mgr = sys::handle_duplicate(drivers, Rights::MANAGE.0 | Rights::TRANSFER.0);
        sys::handle_close(drivers);
        if for_mgr.status != 0 {
            return None;
        }
        start(
            b"devmgr",
            alloc::vec![
                (Role::Resource, 0),
                (Role::BootImage, 1),
                (Role::Job, 2),
                (Role::ServiceDevmgr, 3)
            ],
            &[dup(res)?, dup(image_vmo)?, for_mgr.a1 as u64, dm_theirs],
        )
        .ok()?;
        sys::handle_close(res);
        let (reg_mine, reg_theirs) = chan().ok()?;
        start(
            b"registryd",
            alloc::vec![(Role::ServiceRegistry, 0)],
            &[reg_theirs],
        )
        .ok()?;
        let mut reg = rt::fs::Fs::new(reg_mine);
        // `/svc/memd` (T322): the registry forwards the opens of it to this session's scope at `memd` (the volume servers register as pagers through it)
        if let Some((listener, _)) = &scope {
            if let Some(l) = dup(*listener) {
                let _ = reg.publish(b"memd", l);
            }
        }
        // the clock service is a second client of the device manager
        let (cd_mine, cd_theirs) = chan().ok()?;
        let req = proto::devmgr::encode_connect(1);
        if sys::channel_write(dm_mine, req.as_ptr(), req.len(), &cd_theirs, 1).status != 0 {
            return None;
        }
        if sys::object_wait(dm_mine, rt::abi::signals::READABLE, sys::clock_get() + 3000).status
            != 0
        {
            return None;
        }
        let mut rb = [0u8; 16];
        sys::channel_read(dm_mine, rb.as_mut_ptr(), 16, core::ptr::null_mut(), 0);
        let clock_pub = reg.clone_conn(proto::file::rights::ALL).ok()?;
        start(
            b"clockd",
            alloc::vec![(Role::ServiceDevmgr, 0), (Role::ServiceRegistry, 1)],
            &[cd_mine, clock_pub.ch],
        )
        .ok()?;
        let vol_pub = reg.clone_conn(proto::file::rights::ALL).ok()?;
        start(
            b"volmgr",
            alloc::vec![
                (Role::ServiceDevmgr, 0),
                (Role::ServiceRegistry, 1),
                (Role::BootImage, 2)
            ],
            &[dm_mine, vol_pub.ch, dup(image_vmo)?],
        )
        .ok()?;
        // the shell may open volumes and may not publish
        let sh_reg = reg
            .clone_conn(proto::file::rights::ALL & !proto::file::rights::PUBLISH)
            .ok()?;
        Some((reg, sh_reg))
    })();
    // (devmgr holds its job now, if it started; ours is not needed)
    if let Some(j) = devmgr_job.take() {
        sys::handle_close(j);
    }
    // (the registry holds the scope's listener now, or there is no registry: this one is not needed)
    if let Some((listener, _)) = &scope {
        pending.0.retain(|h| h != listener);
        sys::handle_close(*listener);
    }
    let (registry, sh_registry) = match volumes {
        Some((r, s)) => (Some(r), Some(s)),
        None => (None, None),
    };
    if let Some(r) = &sh_registry {
        pending.0.push(r.ch);
    }
    let mut sh_roles = alloc::vec![
        (Role::Tty, 0),
        (Role::ServiceFs, 1),
        (Role::ServiceLaunch, 2)
    ];
    let mut sh_handles = alloc::vec![tty_sh, sh_fs.ch, launch_sh];
    let mut halt_init = None;
    if let Some(ctl_sh) = ctl_sh {
        let (hi, halt_sh) = chan()?;
        pending.0.push(halt_sh);
        halt_init = Some(hi);
        sh_roles.push((Role::ServiceConsole, 3));
        sh_roles.push((Role::ServiceInit, 4));
        sh_handles.push(ctl_sh);
        sh_handles.push(halt_sh);
    }
    if let Some(r) = sh_registry {
        sh_roles.push((Role::ServiceRegistry, sh_handles.len() as u32));
        sh_handles.push(r.ch);
    }
    if let Ok(t) = tmp_conn {
        sh_roles.push((Role::TmpDir, sh_handles.len() as u32));
        sh_handles.push(t.ch);
    }
    sh_roles.push((Role::FsRoot, sh_handles.len() as u32));
    sh_handles.push(programs_root.ch);
    if let Some(d) = dev_conn {
        sh_roles.push((Role::DevDir, sh_handles.len() as u32));
        sh_handles.push(d.ch);
    }
    if let Some((c, ctl)) = proc_conn {
        sh_roles.push((Role::ProcDir, sh_handles.len() as u32));
        sh_handles.push(c.ch);
        sh_roles.push((Role::ServiceProc, sh_handles.len() as u32));
        sh_handles.push(ctl);
    }
    pending.0.clear(); // (the shell's startup message takes them)
    let sh = start_env(
        who.profile.shell.as_bytes(),
        sh_roles,
        &sh_handles,
        alloc::vec![[&b"PROFILE="[..], who.text.as_bytes()].concat()],
    )?;
    Ok(Stack {
        session,
        memfsd,
        launcher,
        consoled,
        sh,
        halt: halt_init,
        registry,
        term: term_init,
    })
}

/// End a session: stop the shell first (which closes the terminal and so ends the console server
/// once it has flushed the serial line), then the rest.
pub fn stop_stack(mut s: Stack) {
    use rt::sys;
    // make every volume durable before the session's processes are killed (a volume server commits a couple of seconds
    // after a change; ending the session would lose that)
    if let Some(mut r) = s.registry.take() {
        if let Ok(names) = r.read_dir() {
            for e in names.iter().filter(|e| e.name.starts_with(b"vol-uuid-")) {
                if let Ok(mut v) = r.open_retry(
                    &e.name,
                    proto::file::flags::DIRECTORY,
                    proto::file::rights::READ | proto::file::rights::WRITE,
                    sys::clock_get() + 1000,
                ) {
                    let _ = v.sync();
                    v.close();
                }
            }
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
    if let Some(h) = s.halt {
        sys::handle_close(h);
    }
}

/// The supervisor (S4-SPEC section 10): start `memfsd`, `launcher`, `consoled` and `sh`; when the
/// shell exits (or any service dies) end the session and start a fresh one; on `halt` end it and
/// return 0, which lets the kernel run its leak checks and power off.
pub fn supervise(
    powers: &Powers,
    serial: u64,
    image_vmo: u64,
    img: &[u8],
    entries: &[proto::bootimg::Entry],
    recovery: bool,
) -> i32 {
    let mut profiles = load_profiles(img, entries);
    let profs: Vec<profile::Profile> = profiles.iter().map(|l| l.profile.clone()).collect();
    if profile::check_homes_distinct(&profs).is_err() {
        rt::sys::debug_write(b"sessiond: two profiles share a home\n");
        return 43;
    }
    // the manifest: whether this image enables autologin (development images only)
    let manifest = image_entry(img, entries, b"etc/boot")
        .and_then(|b| core::str::from_utf8(b).ok())
        .unwrap_or("");
    let autologin_enabled = manifest.lines().any(|l| l.trim() == "autologin=on");
    // `authd`: the only process that holds credential verifiers; this manager asks it and never sees one
    let Some(authd) = start_authd(image_vmo, img, entries, recovery) else {
        rt::sys::debug_write(b"sessiond: authd could not start\n");
        return 46;
    };
    let mut console = Login {
        serial,
        pending: Vec::new(),
    };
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
        let who = match choose_profile(
            &mut console,
            &authd,
            &mut profiles,
            autologin_enabled,
            recovery,
        ) {
            Ok(w) => w,
            Err(code) => return code,
        };
        let stack = match start_stack(powers, Term::Serial(serial), image_vmo, img, entries, &who) {
            Ok(s) => s,
            Err(code) => {
                sys::debug_write(b"sessiond: the session could not start\n");
                return code;
            }
        };
        let port = sys::port_create();
        if port.status != 0 {
            return 41;
        }
        let port = port.a1 as u64;
        let watched = [
            Some(stack.sh),
            stack.consoled,
            Some(stack.launcher),
            Some(stack.memfsd),
        ];
        for (i, h) in watched.iter().enumerate() {
            if let Some(h) = h {
                sys::port_bind(port, *h, signals::TERMINATED, i as u64);
            }
        }
        if let Some(h) = stack.halt {
            sys::port_bind(port, h, signals::READABLE, 9);
        }
        let r = sys::port_wait(port, u64::MAX);
        sys::handle_close(port);
        if r.status != 0 {
            stop_stack(stack);
            return 42;
        }
        // A port reports the oldest ready thing first, and `consoled` ends (code 0) when the shell's console closes, a moment
        // before the shell itself is reported ended: that order is the shell ending, not a service dying.
        let consoled_exit = match (r.a1 as u64, stack.consoled) {
            (supervise::KEY_CONSOLED, Some(c)) => {
                let e = sys::process_exit_code(c);
                (e.status == 0).then_some(e.a1 as u64)
            }
            _ => None,
        };
        let end = supervise::session_end(r.a1 as u64, consoled_exit);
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
                sys::debug_write(b"sessiond: a service died, restarting the session\n");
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
    /// The next request id for a request that changes state (OD208): `authd` remembers the reply to each of the last 16.
    next_id: core::cell::Cell<u32>,
}

pub fn start_authd(
    image_vmo: u64,
    img: &[u8],
    entries: &[proto::bootimg::Entry],
    recovery: bool,
) -> Option<Authd> {
    use rt::abi::rights::Rights;
    let e = entries.iter().find(|e| e.name == b"bin/authd")?;
    let bin = img.get(e.offset as usize..(e.offset + e.size) as usize)?;
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return None;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    let image = rt::sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if image.status != 0 {
        return None;
    }
    let startup = proto::startup::Startup {
        args: alloc::vec![b"authd".to_vec()],
        env: if recovery {
            alloc::vec![b"RECOVERY=1".to_vec()]
        } else {
            Vec::new()
        },
        roles: alloc::vec![(Role::ServiceAuth, 0), (Role::BootImage, 1)],
        ..proto::startup::Startup::default()
    };
    let bytes = startup.encode_inline().ok()?;
    rt::spawn::spawn(bin, &bytes, &[theirs, image.a1 as u64]).ok()?;
    Some(Authd {
        ch: mine,
        next_id: core::cell::Cell::new(1),
    })
}

impl Authd {
    /// One request, one reply (a lost `authd` answers `gone`).
    pub fn ask(&self, req: &str) -> String {
        use rt::abi::signals;
        use rt::sys;
        sys::channel_write(self.ch, req.as_ptr(), req.len(), core::ptr::null(), 0);
        let w = sys::object_wait(self.ch, signals::READABLE | signals::PEER_CLOSED, u64::MAX);
        if w.status != 0 {
            return String::from("gone");
        }
        let mut buf = [0u8; 128];
        let r = sys::channel_read(
            self.ch,
            buf.as_mut_ptr(),
            buf.len(),
            core::ptr::null_mut(),
            0,
        );
        if r.status != 0 {
            return String::from("gone");
        }
        String::from_utf8_lossy(&buf[..r.a1]).into_owned()
    }

    /// One credential set, `authd`'s only request that changes state: it carries a fresh request id first (OD208), so a repeat of it
    /// (this client waits for the reply without a timeout and never resends, but the protocol allows it) is answered with the first
    /// reply and acts once.
    pub fn set(&self, name: &str, pw: &str) -> String {
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1).max(1));
        self.ask(&alloc::format!("set {id} {name} {pw}"))
    }

    pub fn count(&self) -> usize {
        self.ask("count").parse().unwrap_or(0)
    }
}

/// The login prompts, on the serial line (before the console server of a session exists, and after it is gone).
pub struct Login {
    pub serial: u64,
    pub pending: Vec<u8>,
}

impl Login {
    pub fn say(&self, text: &str) {
        let _ = io::write_all(self.serial, text.as_bytes());
    }

    /// Show `prompt`, read one line (echoed unless `secret`); `None` when the terminal is gone.
    pub fn line(&mut self, prompt: &str, secret: bool) -> Option<String> {
        self.say(prompt);
        let mut line: Vec<u8> = Vec::new();
        loop {
            if self.pending.is_empty() {
                let mut buf = [0u8; 64];
                match io::read(self.serial, &mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                }
            }
            let b = self.pending.remove(0);
            match b {
                b'\r' | b'\n' => {
                    // (a \n straight after \r belongs to the same Enter)
                    if b == b'\r' && self.pending.first() == Some(&b'\n') {
                        self.pending.remove(0);
                    }
                    self.say("\r\n");
                    return Some(String::from_utf8_lossy(&line).into_owned());
                }
                0x7f | 0x08 => {
                    if line.pop().is_some() && !secret {
                        self.say("\x08 \x08");
                    }
                }
                b if b >= 0x20 && line.len() < 200 => {
                    line.push(b);
                    if !secret {
                        self.say(core::str::from_utf8(&[b]).unwrap_or("?"));
                    }
                }
                _ => {}
            }
        }
    }
}

/// A profile for the first user, made by the setup session: the image's shared home, no extra program grants.
pub fn setup_profile(name: &str) -> Option<Loaded> {
    let text = alloc::format!("{{ \"name\": \"{name}\", \"uid\": 1000, \"home\": \"home\" }}");
    let p = profile::Profile::parse(&text).ok()?;
    Some(Loaded { profile: p, text })
}

/// Decide who gets a session now (the boot policy of `auth::boot`), prompting as the plan says. `Err` is an exit code.
pub fn choose_profile(
    console: &mut Login,
    authd: &Authd,
    profiles: &mut Vec<Loaded>,
    autologin_enabled: bool,
    recovery: bool,
) -> Result<Loaded, i32> {
    loop {
        let names: Vec<&str> = profiles.iter().map(|l| l.profile.name.as_str()).collect();
        let profs: Vec<profile::Profile> = profiles.iter().map(|l| l.profile.clone()).collect();
        let auto = match profile::pick_autologin(&profs) {
            Ok(p) => p.map(|p| p.name.as_str()),
            Err(_) => None,
        };
        let facts = auth::boot::Facts {
            profiles: &names,
            autologin_profile: auto,
            autologin_enabled,
            credentials: authd.count(),
            recovery_requested: recovery,
        };
        match auth::boot::decide(&facts) {
            auth::boot::Plan::Autologin(n) => {
                rt::sys::debug_write(alloc::format!("sessiond: autologin: {n}\n").as_bytes());
                if let Some(l) = profiles.iter().find(|l| l.profile.name == n) {
                    return Ok(l.clone());
                }
            }
            auth::boot::Plan::Locked => {
                rt::sys::debug_write(b"sessiond: profiles exist but nobody can log in\n");
                return Err(45);
            }
            auth::boot::Plan::Setup => {
                // the setup session: it can create the first profile and its credential, and nothing else
                let mut setup = auth::boot::Setup::new();
                console.say("setup: this system has no users yet\r\n");
                loop {
                    let Some(name) = console.line("new user name: ", false) else {
                        return Err(47);
                    };
                    let Ok(name) = setup.create(&name) else {
                        console
                            .say("that name will not do (lower case letters, digits, - and _)\r\n");
                        continue;
                    };
                    let Some(pw) = console.line("password: ", true) else {
                        return Err(47);
                    };
                    if authd.set(&name, &pw) != "ok" {
                        console.say("the credential could not be set\r\n");
                        return Err(48);
                    }
                    let Some(l) = setup_profile(&name) else {
                        return Err(49);
                    };
                    profiles.push(l.clone());
                    console.say("setup: done\r\n");
                    // the setup session has done its one thing and is gone; the new user's session starts
                    return Ok(l);
                }
            }
            auth::boot::Plan::Login | auth::boot::Plan::LoginWithRecovery => {
                let Some(name) = console.line("login: ", false) else {
                    return Err(47);
                };
                if name.is_empty() {
                    continue;
                }
                if name == "!reset" {
                    if authd.ask("reset-allowed") != "ok" {
                        console.say(
                            "recovery refused: it needs the console's recovery request at boot\r\n",
                        );
                        continue;
                    }
                    let Some(who) = console.line("reset which user: ", false) else {
                        return Err(47);
                    };
                    let Some(pw) = console.line("new password: ", true) else {
                        return Err(47);
                    };
                    let ok = profiles.iter().any(|l| l.profile.name == who)
                        && authd.set(&who, &pw) == "ok";
                    console.say(if ok {
                        "credential reset\r\n"
                    } else {
                        "reset failed\r\n"
                    });
                    continue;
                }
                let Some(pw) = console.line("password: ", true) else {
                    return Err(47);
                };
                let known = profiles.iter().find(|l| l.profile.name == name);
                if authd.ask(&alloc::format!("check {name} {pw}")) == "ok" {
                    if let Some(l) = known {
                        rt::sys::debug_write(
                            alloc::format!("sessiond: login: {name}\n").as_bytes(),
                        );
                        return Ok(l.clone());
                    }
                }
                console.say("login incorrect\r\n");
            }
        }
    }
}
