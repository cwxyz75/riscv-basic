//! `volmgr`: the volume manager (FS-SPEC section 6, steps 5d and 5e). It asks the device manager for every block device, probes
//! each for a doofs superblock (a hostile device costs eight block reads; anything else is logged and ignored), reads the mount
//! table (`etc/mounts` in the boot image: a pure mapping from uuid to local name), decides with `mounts::plan` what to publish
//! (a cloned disk is refused; names come from the table, never from the disk), starts one `fsd` per volume and publishes it in
//! the registry as `vol-uuid-<hex>` and, if the table maps the uuid, `vol-<name>`. A volume server that dies is restarted
//! (it remounts from the newest valid superblock), its names republished; clients see `UNAVAILABLE` meanwhile.
//!
//! Discovery follows `mounts::discovery` (T286): a device that is `Busy` (its previous driver winding down) is opened again for up
//! to 5 s; a probe that cannot read the device just after it was `Busy` is tried again for up to 5 s more (the old driver's last
//! moments are not a verdict on the disk); a readable device with no volume is never probed twice. Each stage is said on the
//! console with the clock (`volmgr: t=<ms> ...`) and how long it took, so that a slow start names its slow stage.
//!
//! (The registry's names are flat, so the spec's `/svc/vol/by-uuid/<hex>` and `/svc/vol/<name>` are `vol-uuid-<hex>` and
//! `vol-<name>` for now: work item T118.)
//!
//! Handles: `ServiceDevmgr`, `ServiceRegistry` (a connection with PUBLISH), `BootImage` (for `bin/fsd` and `etc/mounts`), and optionally
//! `ServiceInit`: a control channel (`[txid u32][op u16][pad u16][index u8]`; op 1 `Status` answers `[txid][status i32]` and per volume
//! `[running u8][refused u8][restarts u32][device u16]`; op 2 `Restart` of volume `index` answers `[txid][status i32]`: a running server is ended
//! and restarted, one that is down is started now).
//!
//! **Allocations** (FA9, OD422). Discovery and the first starts are start-up: a refusal of the heap aborts, and each volume's names and arguments
//! are built there once. After that a refusal for room (the heap, or the kernel's or the device manager's `NoMemory`) fails the one restart it was
//! for: the volume is **down: restart refused for memory** (said on the console and in `Status`), the manager goes on, and nothing tries again by
//! itself (CONCURRENCY rule 4); `Restart` asks for it.
#![no_std]
#![no_main]

/// Log to the serial line unless the parent asked for quiet (`QUIET=1`: a user's session).
static QUIET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
macro_rules! say {
    ($($a:tt)*) => {
        if !QUIET.load(core::sync::atomic::Ordering::Relaxed) {
            rt::println!($($a)*);
        }
    };
}

use falloc::{try_format, FString, FVec, NoMemory, OrAbort};
use mounts::{discovery, Decision, Found};
use proto::devmgr;
use proto::startup::{Role, Startup};
use rt::abi::signals;
use rt::blk::BlkDevice;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

#[path = "../refusal.rs"]
mod refusal;
use refusal::{refused, room, Fail, Handles};

/// The port key of the control channel (the volumes' are their indices).
const CONTROL: u64 = u64::MAX;

/// A volume server is restarted this many times, then left down.
const MAX_RESTARTS: u32 = 5;

struct Volume {
    device: u16,
    uuid_hex: mounts::UuidHex,
    name: Option<FString>,
    readonly: bool,
    /// What a start needs, built once: the server's `sub=` argument, and the names published.
    sub_arg: Option<FString>,
    by_uuid: FString,
    by_name: Option<FString>,
    proc: Option<u64>,
    restarts: u32,
    /// The last restart was refused for memory and none has been made since.
    refused: bool,
}

impl Volume {
    fn refuse(&mut self) {
        self.refused = true;
        // (said whatever `QUIET` is: the volume is down)
        rt::println!(
            "volmgr: volume {} down: restart refused for memory",
            self.uuid_hex
        );
    }
}

/// One OpenBlock exchange: the status and the block channel; `Ok(None)` if the device manager does not answer.
fn open_block(dm: u64, txid: u32, index: u16) -> Result<Option<Opened>, Fail> {
    let req = devmgr::encode_open_block_at(txid, index)?;
    let w = sys::channel_write(dm, req.as_ptr(), req.len(), core::ptr::null(), 0);
    if w.status != 0 {
        return match room(w.status) {
            true => Err(Fail::Room),
            false => Ok(None),
        };
    }
    let until = sys::clock_get() + 5000;
    loop {
        if sys::object_wait(dm, signals::READABLE, until).status != 0 {
            return Ok(None);
        }
        let mut buf = [0u8; 64];
        let mut hs = [0u64; 2];
        let r = sys::channel_read(dm, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len());
        if r.status != 0 {
            return Ok(None);
        }
        // (a late reply to a request that was given up on is dropped, its handles closed)
        if r.a1 >= 4 && buf[..4] != txid.to_le_bytes() {
            for &h in &hs[..r.a2.min(hs.len())] {
                sys::handle_close(h);
            }
            continue;
        }
        return Ok(devmgr::decode_reply(&buf[..r.a1])
            .map(|(_, status)| (status, (r.a2 == 1).then_some(hs[0]))));
    }
}

type Opened = (devmgr::Status, Option<u64>);

/// The exit code for a wait that failed (WN7).
const EXIT_WAIT: i32 = 7;

/// Let `ms` pass between two tries: a timed wait on a user signal of `dm` that nobody raises. A wait that fails is a defect that would make the tries
/// follow each other with no pause, so it ends the manager.
fn nap(dm: u64, ms: u64) {
    let w = sys::object_wait(dm, 1 << 24, sys::clock_get() + ms);
    if let Err(status) = supervise::wait::woken(w.status) {
        say!("volmgr: a wait failed: status {status}");
        sys::exit(EXIT_WAIT);
    }
}

/// OpenBlock, retrying while the previous driver for the device winds down (`Busy`, up to `discovery::BUSY_MS`).
fn open_block_retry(dm: u64, txid: &mut u32, index: u16) -> Result<Option<Opened>, Fail> {
    let mut d = discovery::Device::new(sys::clock_get());
    loop {
        *txid += 1;
        let Some((st, h)) = open_block(dm, *txid, index)? else {
            return Ok(None);
        };
        // (refused for memory: not asked again)
        if st == devmgr::Status::NoMemory
            || d.opened(opened(st, h), sys::clock_get()) != discovery::Next::OpenAgain
        {
            return Ok(Some((st, h)));
        }
        if let Some(h) = h {
            sys::handle_close(h);
        }
        nap(dm, 20);
    }
}

/// The device manager's answer, as the discovery decision sees it.
fn opened(st: devmgr::Status, h: Option<u64>) -> discovery::Opened {
    match (st, h) {
        (devmgr::Status::Ok, Some(_)) => discovery::Opened::Ok,
        (devmgr::Status::Busy, _) => discovery::Opened::Busy,
        (devmgr::Status::NoDevice, _) => discovery::Opened::NoDevice,
        _ => discovery::Opened::Failed,
    }
}

/// What discovery found on one device.
enum Discovered {
    /// A volume, and the channel to its driver.
    Volume(fsfmt::Superblock, u64),
    /// Not served (said on the console).
    Ignored,
    /// There is no such device.
    End,
    /// The device manager did not answer.
    Lost,
}

/// Open and probe device `index`, retrying as `mounts::discovery` decides (T286: a probe that fails just after the device was Busy
/// is the old driver's last moments, not a verdict). Each outcome is said with the clock and how long it took, so that a slow start
/// names its slow stage.
fn discover(dm: u64, txid: &mut u32, index: u16) -> Discovered {
    let t0 = sys::clock_get();
    let mut d = discovery::Device::new(t0);
    let mut probes = 0u32;
    let mut failed_said = false;
    loop {
        *txid += 1;
        let (st, h) = match open_block(dm, *txid, index) {
            Ok(Some(x)) => x,
            Ok(None) | Err(Fail::Room | Fail::Code(_)) => return Discovered::Lost,
            Err(Fail::Heap) => Err::<Opened, _>(NoMemory).or_abort("the request for a device"),
        };
        if st == devmgr::Status::NoMemory {
            say!("volmgr: device {index}: no memory to open it, ignored");
            return Discovered::Ignored;
        }
        match d.opened(opened(st, h), sys::clock_get()) {
            discovery::Next::OpenAgain => {
                if let Some(h) = h {
                    sys::handle_close(h);
                }
                if st != devmgr::Status::Busy && !failed_said {
                    // (said once: an open that failed after Busy, the old driver's claim still being taken down)
                    failed_said = true;
                    say!(
                        "volmgr: t={} device {index}: open {st:?} after Busy: opening again",
                        sys::clock_get()
                    );
                }
                nap(dm, 20);
                continue;
            }
            discovery::Next::End => return Discovered::End,
            discovery::Next::Probe => {}
            _ => {
                let now = sys::clock_get();
                say!(
                    "volmgr: t={now} device {index}: {st:?} after {} ms, ignored",
                    now - t0
                );
                if let Some(h) = h {
                    sys::handle_close(h);
                }
                return Discovered::Ignored;
            }
        }
        let Some(ch) = h else {
            return Discovered::Ignored;
        };
        probes += 1;
        let p0 = sys::clock_get();
        let probe = match BlkDevice::open(ch) {
            Some(mut dev) => fsfmt::probe_volume(&mut dev),
            None => fsfmt::Probe::Unreadable,
        };
        let now = sys::clock_get();
        let kind = match &probe {
            fsfmt::Probe::Volume(_) => discovery::Probed::Volume,
            fsfmt::Probe::NotVolume => discovery::Probed::NotVolume,
            fsfmt::Probe::Unreadable => discovery::Probed::Unreadable,
        };
        let busy = if d.was_busy() { ", after Busy" } else { "" };
        match (d.probed(kind, now), probe) {
            (discovery::Next::Use, fsfmt::Probe::Volume(sb)) => {
                say!(
                    "volmgr: t={now} device {index}: doofs volume {} {:?} (probe {probes} took {} ms, {} ms in all{busy})",
                    mounts::uuid_hex(&sb.uuid),
                    sb.label_str(),
                    now - p0,
                    now - t0
                );
                return Discovered::Volume(sb, ch);
            }
            (discovery::Next::OpenAgain, _) => {
                // (said once: the outcome line gives the count)
                if probes == 1 {
                    say!(
                        "volmgr: t={now} device {index}: unreadable (probe {probes} took {} ms{busy}): probing again",
                        now - p0
                    );
                }
                sys::handle_close(ch);
                nap(dm, 20);
            }
            (_, p) => {
                let what = if matches!(p, fsfmt::Probe::Unreadable) {
                    "unreadable"
                } else {
                    "not a doofs volume"
                };
                say!(
                    "volmgr: t={now} device {index}: {what} (probe {probes} took {} ms, {} ms in all{busy}), ignored",
                    now - p0,
                    now - t0
                );
                sys::handle_close(ch);
                return Discovered::Ignored;
            }
        }
    }
}

/// What every start of a volume server takes.
struct Serve {
    image: rt::spawn::ImageRef,
    reg: rt::fs::Fs,
    clock_view: Option<rt::fs::Fs>,
}

/// Is a refused connection (to the clock's view, to `memd`) one for room?
fn optional(r: Result<rt::fs::Fs, rt::fs::FsError>) -> Result<Option<u64>, Fail> {
    match r {
        Ok(c) => Ok(Some(c.ch)),
        Err(e) if room(e.status()) => Err(Fail::Room),
        Err(_) => Ok(None),
    }
}

/// Start the volume server for `v` on block channel `blk` (taken, whatever happens), and publish its names.
fn start(v: &mut Volume, blk: u64, s: &mut Serve) -> Result<(), Fail> {
    let mut handles = Handles::new();
    let mut roles = [(Role::BlockDevice, 0u32); 6];
    let mut n = 0;
    let mut add = |roles: &mut [(Role, u32); 6], role: Role, at: u32| {
        // INVARIANT: at most six roles
        roles[n] = (role, at);
        n += 1;
    };
    add(&mut roles, Role::BlockDevice, handles.push(blk));
    // a connection to a registry view that allows `clock`, for file times (none: the server uses time since boot)
    if let Some(c) = s.clock_view.as_mut() {
        if let Some(h) = optional(c.clone_conn(proto::file::rights::READ))? {
            add(&mut roles, Role::ServiceRegistry, handles.push(h));
        }
    }
    // a connection to `memd` (T322, `/svc/memd` of the session's registry), if there is one: the server registers its cache as a pager and trims it
    // when memory is short
    if let Some(h) = optional(s.reg.open_plain(b"memd", 0, proto::file::rights::READ))? {
        add(&mut roles, Role::ServiceMemd, handles.push(h));
    }
    // the listeners' other ends, published once the server is ready (closed here on any failure before that)
    let mut published = Handles::new();
    let listeners = 1 + usize::from(v.by_name.is_some());
    for role in [Role::ServiceListener, Role::ServiceListenerAlt]
        .into_iter()
        .take(listeners)
    {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(refused(c.status, 1));
        }
        add(&mut roles, role, handles.push(c.a1 as u64));
        published.push(c.a2 as u64);
    }
    // the server writes a byte here once it has mounted the volume; its exit first closes it
    let rc = sys::channel_create();
    if rc.status != 0 {
        return Err(refused(rc.status, 1));
    }
    let mut ready = Handles::new();
    ready.push(rc.a1 as u64);
    let ready_mine = rc.a1 as u64;
    add(&mut roles, Role::Ready, handles.push(rc.a2 as u64));
    let mut startup = Startup::default();
    startup.push_arg(b"fsd")?;
    if v.readonly {
        startup.push_arg(b"ro")?;
    }
    if let Some(sub) = &v.sub_arg {
        startup.push_arg(sub.as_bytes())?;
    }
    for r in &roles[..n] {
        startup.push_role(r.0, r.1)?;
    }
    let bytes = startup.encode_inline().map_err(|e| match e {
        proto::startup::StartupError::NoMemory => Fail::Heap,
        _ => Fail::Code(1),
    })?;
    let (hs, n) = handles.give();
    let p = s
        .image
        .spawn(&bytes, &hs[..n])
        .map_err(|e| refusal::spawn_failed(e, 1))?;
    // wait until the server is ready (or gone): a name published before that would hand clients a connection to a server that
    // may then exit (a mount that fails)
    let t0 = sys::clock_get();
    let w = sys::object_wait(
        ready_mine,
        signals::READABLE | signals::PEER_CLOSED,
        t0 + discovery::READY_MS,
    );
    let mut b = [0u8; 1];
    let got = w.status == 0
        && sys::channel_read(ready_mine, b.as_mut_ptr(), 1, core::ptr::null_mut(), 0).status == 0;
    drop(ready);
    let now = sys::clock_get();
    let end = |p: u64| {
        sys::process_kill(p, -1);
        sys::handle_close(p);
    };
    if !got {
        say!(
            "volmgr: t={now} the volume server for {} did not come up ({} after {} ms)",
            v.uuid_hex,
            if w.status == 0 { "it ended" } else { "no word" },
            now - t0
        );
        end(p);
        return Err(Fail::Code(1));
    }
    // (after a restart the old listeners closed with the old server and the registry has marked the names stale, which the
    // caller waited for: a publish replaces a stale name; a publish that fails closes the listener, so the server is useless)
    let (theirs, k) = published.give();
    let names = [Some(&v.by_uuid), v.by_name.as_ref()];
    for (i, (name, &listener)) in names.into_iter().flatten().zip(&theirs[..k]).enumerate() {
        if let Err(e) = s.reg.publish(name.as_bytes(), listener) {
            say!("volmgr: t={now} publish {name}: status {e}");
            end(p);
            // (the failed publish closed its listener; the rest were never handed over)
            for &h in &theirs[i + 1..k] {
                sys::handle_close(h);
            }
            return Err(refused(e.status(), 1));
        }
    }
    v.proc = Some(p);
    v.refused = false;
    say!(
        "volmgr: t={} volume {}: ready in {} ms, published",
        sys::clock_get(),
        v.uuid_hex,
        now - t0
    );
    Ok(())
}

/// Watch volume `i`'s server for its end. A refused watch ends the server (it would be unsupervised).
fn watch(port: u64, v: &mut Volume, i: usize) -> Result<(), Fail> {
    let Some(p) = v.proc else {
        return Ok(());
    };
    let r = sys::port_bind(port, p, signals::TERMINATED, i as u64);
    if r.status != 0 {
        sys::process_kill(p, -1);
        sys::handle_close(p);
        v.proc = None;
        return Err(refused(r.status, 5));
    }
    Ok(())
}

/// One start of volume `i` again: its device opened afresh, its server started and watched.
fn restart(
    dm: u64,
    txid: &mut u32,
    port: u64,
    v: &mut Volume,
    i: usize,
    s: &mut Serve,
) -> Result<(), Fail> {
    // let the registry notice the old listeners closed, so that the names are stale and can be published again
    nap(dm, 200);
    let ch = match open_block_retry(dm, txid, v.device)? {
        Some((devmgr::Status::Ok, Some(ch))) => ch,
        Some((devmgr::Status::NoMemory, _)) => return Err(Fail::Room),
        _ => return Err(Fail::Code(1)),
    };
    start(v, ch, s)?;
    watch(port, v, i)
}

/// A volume recognised at start-up: its record (start-up: a refusal aborts).
fn volume(
    device: u16,
    by_uuid: mounts::UuidHex,
    name: Option<&FString>,
    readonly: bool,
    sub: Option<&FString>,
) -> Result<Volume, NoMemory> {
    let mut uuid_name = FString::new();
    try_format!(&mut uuid_name, "vol-uuid-{by_uuid}")?;
    let by_name = match name {
        Some(n) => {
            let mut s = FString::new();
            try_format!(&mut s, "vol-{n}")?;
            Some(s)
        }
        None => None,
    };
    let sub_arg = match sub {
        Some(sub) => {
            let mut s = FString::new();
            try_format!(&mut s, "sub={sub}")?;
            Some(s)
        }
        None => None,
    };
    Ok(Volume {
        device,
        uuid_hex: by_uuid,
        name: name.map(FString::try_clone).transpose()?,
        readonly,
        sub_arg,
        by_uuid: uuid_name,
        by_name,
        proc: None,
        restarts: 0,
        refused: false,
    })
}

/// Answer the requests waiting on the control channel (see the module comment).
#[allow(clippy::too_many_arguments)]
fn control(
    ctl: u64,
    dm: u64,
    txid: &mut u32,
    port: u64,
    volumes: &mut [Volume],
    reply: &mut FVec<u8>,
    s: &mut Serve,
) -> bool {
    let mut b = [0u8; 16];
    loop {
        let rd = sys::channel_read(ctl, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
        if rd.status != 0 {
            // (a message too big for any request stays queued: the channel is not watched again)
            if rd.status == rt::abi::status::Status::BufferTooSmall.code() {
                return false;
            }
            break;
        }
        if rd.a1 < 8 {
            continue;
        }
        let op = u16::from_le_bytes([b[4], b[5]]);
        let mut status = 0i32;
        reply.clear();
        // (the room was reserved at start-up: none of these can be refused)
        let _ = reply.try_extend_from_slice(&[b[0], b[1], b[2], b[3], 0, 0, 0, 0]);
        match op {
            1 => {
                for v in volumes.iter() {
                    let _ = reply
                        .try_extend_from_slice(&[u8::from(v.proc.is_some()), u8::from(v.refused)]);
                    let _ = reply.try_extend_from_slice(&v.restarts.to_le_bytes());
                    let _ = reply.try_extend_from_slice(&v.device.to_le_bytes());
                }
            }
            2 => {
                let i = if rd.a1 >= 9 {
                    usize::from(b[8])
                } else {
                    usize::MAX
                };
                match volumes.get_mut(i) {
                    None => status = -10,
                    // (its end is seen on the port, and it is restarted as any that ends)
                    Some(v) => match v.proc {
                        Some(p) => {
                            v.restarts = 0;
                            sys::process_kill(p, -3000);
                        }
                        None => {
                            // (asked for by hand: its restarts are counted afresh)
                            v.restarts = 0;
                            if let Err(e) = restart(dm, txid, port, v, i, s) {
                                if e.is_refusal() {
                                    v.refuse();
                                    status = rt::abi::status::Status::NoMemory.code();
                                } else {
                                    status = -10;
                                }
                            }
                        }
                    },
                }
            }
            _ => status = -4,
        }
        if let Some(at) = reply.get_mut(4..8) {
            at.copy_from_slice(&status.to_le_bytes());
        }
        let _ = rt::service::answer(ctl, rd.a3 as u64, reply, &[]);
    }
    sys::object_signals(ctl).a1 as u32 & signals::PEER_CLOSED == 0
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    QUIET.store(
        env.var(b"QUIET") == Some(&b"1"[..]),
        core::sync::atomic::Ordering::Relaxed,
    );
    let (Some(dm), Some(registry), Some(bi)) = (
        env.handle(Role::ServiceDevmgr),
        env.handle(Role::ServiceRegistry),
        env.handle(Role::BootImage),
    ) else {
        return 3;
    };
    let Some(fsd_image) = rt::spawn::boot_entry(bi, b"bin/fsd") else {
        return 4;
    };
    let table = match rt::spawn::boot_entry(bi, b"etc/mounts").and_then(|r| r.bytes()) {
        None => FVec::new(),
        Some(t) => match mounts::parse(&t) {
            Ok(t) => t,
            Err(e) if e.kind == mounts::ErrorKind::NoMemory => {
                Err(NoMemory).or_abort("the mount table")
            }
            Err(e) => {
                say!(
                    "volmgr: etc/mounts is not usable ({:?} at line {}): no names",
                    e.kind,
                    e.line
                );
                FVec::new()
            }
        },
    };
    let mut reg = rt::fs::Fs::new(registry);
    let clock_view = match reg.view(&[&b"clock"[..]], proto::file::rights::READ) {
        Ok(v) => Some(v),
        Err(e) if e.status() == rt::abi::status::Status::NoMemory.code() => {
            Err::<Option<rt::fs::Fs>, _>(NoMemory).or_abort("the clock's view")
        }
        Err(_) => None,
    };
    let mut serve = Serve {
        image: fsd_image,
        reg,
        clock_view,
    };
    // ---- discovery
    let mut txid = 0u32;
    let mut chans: FVec<u64> = FVec::new();
    // every device the device manager lists, until it says there are no more (no count of our own, IOL4)
    let found_all = mounts::discover_all(|index| match discover(dm, &mut txid, index) {
        Discovered::Volume(sb, ch) => {
            chans.try_push(ch).or_abort("the block channels");
            mounts::Probe::Volume(Found {
                device: index,
                uuid: sb.uuid,
                label: FString::try_from_str(sb.label_str()).or_abort("a volume's label"),
            })
        }
        Discovered::Ignored => mounts::Probe::Ignored,
        Discovered::End => mounts::Probe::End,
        Discovered::Lost => mounts::Probe::Lost,
    })
    .or_abort("the volumes found");
    let mut found: FVec<Found> = FVec::try_with_capacity(found_all.len()).or_abort("the volumes");
    for (_, f) in &found_all {
        found
            .try_push(Found {
                device: f.device,
                uuid: f.uuid,
                label: f.label.try_clone().or_abort("a volume's label"),
            })
            .or_abort("the volumes");
    }
    // ---- naming and serving
    let plan = mounts::plan(&table, &found).or_abort("the volume plan");
    let mut volumes: FVec<Volume> = FVec::try_with_capacity(found.len()).or_abort("the volumes");
    for ((f, d), &ch) in found.iter().zip(plan.iter()).zip(chans.iter()) {
        match d {
            Decision::RefuseDuplicate => {
                say!(
                    "volmgr: device {}: a second volume with uuid {}: refused",
                    f.device,
                    mounts::uuid_hex(&f.uuid)
                );
                sys::handle_close(ch);
            }
            Decision::Publish {
                by_uuid,
                name,
                readonly,
                sub,
            } => {
                let mut v = volume(f.device, *by_uuid, name.as_ref(), *readonly, sub.as_ref())
                    .or_abort("a volume's record");
                match start(&mut v, ch, &mut serve) {
                    Ok(()) => say!("volmgr: serving {} as {:?}", v.uuid_hex, v.name),
                    Err(Fail::Heap) => Err::<(), _>(NoMemory).or_abort("a volume server's start"),
                    // (kept, down: `Restart` asks for it)
                    Err(Fail::Room) => v.refuse(),
                    Err(Fail::Code(_)) => continue,
                }
                volumes.try_push(v).or_abort("the volumes");
            }
        }
    }
    say!(
        "volmgr: up, {} volume(s)",
        volumes.iter().filter(|v| v.proc.is_some()).count()
    );
    // ---- supervision
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    let port = p.a1 as u64;
    for (i, v) in volumes.iter_mut().enumerate() {
        if watch(port, v, i).is_err() {
            return 5;
        }
    }
    // the control channel, and the room its replies take
    let ctl = env.handle(Role::ServiceInit);
    let mut reply: FVec<u8> =
        FVec::try_with_capacity(8 + 8 * volumes.len()).or_abort("the status reply");
    if let Some(ctl) = ctl {
        let r = sys::port_bind(port, ctl, signals::READABLE | signals::PEER_CLOSED, CONTROL);
        if r.status != 0 {
            return 5;
        }
    }
    loop {
        let r = sys::port_wait(port, u64::MAX);
        // (not a refusal for room: the wait cannot be refused (WN3))
        if r.status != 0 {
            return 6;
        }
        if r.a1 as u64 == CONTROL {
            let Some(ctl) = ctl else { continue };
            let listen = control(
                ctl,
                dm,
                &mut txid,
                port,
                &mut volumes,
                &mut reply,
                &mut serve,
            );
            // (a level binding: one left bound with its message unread, or its peer gone, would be reported for ever)
            if listen {
                let _ = sys::port_rearm(port, CONTROL);
            } else {
                let _ = sys::port_unbind(port, CONTROL);
            }
            continue;
        }
        let i = r.a1;
        let Some(v) = volumes.get_mut(i) else {
            continue;
        };
        if let Some(old) = v.proc.take() {
            sys::handle_close(old);
        }
        // restart it, retrying (a start can fail: the old driver still winding down, a mount that did not work yet); a refusal for memory
        // ends the attempts (the module comment)
        loop {
            if v.restarts >= MAX_RESTARTS {
                say!("volmgr: volume {} keeps failing: left down", v.uuid_hex);
                break;
            }
            v.restarts += 1;
            say!(
                "volmgr: volume {} ended: restart {}",
                v.uuid_hex,
                v.restarts
            );
            match restart(dm, &mut txid, port, v, i, &mut serve) {
                Ok(()) => break,
                Err(e) if e.is_refusal() => {
                    v.refuse();
                    break;
                }
                Err(_) => {}
            }
        }
    }
}
