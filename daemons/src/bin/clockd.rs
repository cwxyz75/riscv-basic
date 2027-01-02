//! `clockd`: the wall-clock service (FS-SPEC section 7, step C1). It claims the real-time clock from the device manager (a
//! goldfish RTC on QEMU `virt`: nanoseconds since the epoch in two registers), keeps a `clockmodel` that combines each reading
//! with the monotonic clock, re-reads it every minute, and serves `/svc/clock` (`proto::clock`): `Now`, and `Set` for a connection opened with
//! WRITE (SGN5). With no RTC the quality is `Unset` and the wall time is the monotonic time.
//!
//! It writes the **clock page** every program reads (`clockmodel::page`) and sets the **clock object** each time the clock jumps (`clock_set`; there is no
//! slewing): a correction of the device's of `clockmodel::STEP_MIN` or more, and every `Set`.
//!
//! Handles: `ServiceDevmgr` (to claim the device), `ServiceRegistry` (a connection with PUBLISH, to publish `clock`), and, from whoever starts
//! the programs that read them, `Clock` (the page's VMO, writable), `ClockStep` (the clock object, SET) and `Ready` (a channel:
//! the call on it is answered after the first reading of the device).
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

use clockmodel::page::Page;
use clockmodel::{ClockModel, Quality};
use proto::clock as pc;
use proto::devmgr;
use proto::startup::Role;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits;

const RTC_VA: u64 = 0x600_0000;
const PAGE_VA: u64 = 0x601_0000;
const PF_R: u64 = 1;
/// Goldfish RTC registers: reading TIME_LOW latches TIME_HIGH.
const TIME_LOW: usize = 0x00;
const TIME_HIGH: usize = 0x04;
/// Read the device again this often (ticks, which are milliseconds).
const RESYNC: u64 = 60_000;

enum Conn {
    Listener,
    Client { may_set: bool },
}

/// Nanoseconds from the monotonic clock (the kernel's own unit).
fn mono_ns() -> u64 {
    sys::clock_ns()
}

fn read_rtc() -> u64 {
    // SAFETY: RTC_VA maps the device's register page read-only for this process (`app_main`); the two 32-bit reads are
    // what the device defines (a read of the low word latches the high word).
    unsafe {
        let low = core::ptr::read_volatile((RTC_VA as usize + TIME_LOW) as *const u32);
        let high = core::ptr::read_volatile((RTC_VA as usize + TIME_HIGH) as *const u32);
        (u64::from(high) << 32) | u64::from(low)
    }
}

struct Clockd {
    core: Core<Conn>,
    model: ClockModel,
    rtc: bool,
    next_sync: u64,
    /// The clock page, mapped writable, if this clockd was given one.
    page: Option<&'static Page>,
    /// The clock object, with SET (0: none).
    clock: u64,
}

impl Clockd {
    fn resync(&mut self) {
        if self.rtc {
            let before = mono_ns();
            let wall = read_rtc();
            if self.model.sync(wall, before, mono_ns()) {
                self.stepped();
            }
        }
        self.next_sync = sys::clock_get() + RESYNC;
    }

    /// The clock has jumped: the page first, then the kernel's clock object (`clock_set` with STEP), which turns the timers armed on it and raises
    /// `STEPPED`, so that whoever is told, or woken, reads the new page.
    fn stepped(&mut self) {
        let p = self.model.params();
        if let Some(page) = self.page {
            page.write(p);
        }
        if self.clock != 0 {
            sys::clock_set(self.clock, p.offset, p.ppb, true);
        }
    }
}

fn quality_code(q: Quality) -> u8 {
    match q {
        Quality::Unset => pc::quality::UNSET,
        Quality::FromRtc => pc::quality::FROM_RTC,
        Quality::Synced => pc::quality::SYNCED,
    }
}

impl Service for Clockd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        if matches!(self.core.conn(key), Some(Conn::Listener)) {
            // a forwarded Open: the client's endpoint becomes a connection in an account of its own
            let open = proto::file::decode_request(msg)
                .ok()
                .filter(|r| r.op == proto::file::op::OPEN && r.payload.is_empty());
            let (Some(open), 1) = (open, hs.len()) else {
                for &h in hs {
                    sys::handle_close(h);
                }
                return;
            };
            // (the registry forwards only rights the view the open came through holds)
            let may_set = open.rights & proto::file::rights::WRITE != 0;
            let limits = Limits::NONE;
            let Ok(account) = self.core.open_account(svc::ROOT, limits) else {
                sys::handle_close(hs[0]);
                return;
            };
            if self
                .core
                .add_conn(hs[0], account, Conn::Client { may_set })
                .is_none()
            {
                sys::handle_close(hs[0]);
                let _ = self.core.accounts().close(account);
            }
            return;
        }
        for &h in hs {
            sys::handle_close(h);
        }
        let may_set = matches!(self.core.conn(key), Some(Conn::Client { may_set: true }));
        let (txid, request) = match pc::decode_request(msg) {
            Ok(r) => r,
            Err(Some(t)) => {
                let _ = self.core.reply_copy(
                    rq,
                    &pc::reply_bytes(t, pc::status::BAD_REQUEST, 0, 0),
                    None,
                );
                return;
            }
            Err(None) => return self.core.violation(key),
        };
        let mut status = pc::status::OK;
        if let pc::Request::Set(wall) = request {
            if may_set {
                self.model.set(wall, mono_ns());
                self.stepped();
            } else {
                status = pc::status::DENIED;
            }
        }
        let reply = pc::reply_bytes(
            txid,
            status,
            self.model.now(mono_ns()),
            quality_code(self.model.quality()),
        );
        let _ = self.core.reply_copy(rq, &reply, None);
    }

    fn closed(&mut self, _conn: Conn) {}

    fn next_deadline(&mut self) -> Option<u64> {
        Some(self.next_sync)
    }

    fn tick(&mut self) {
        if sys::clock_get() >= self.next_sync {
            self.core.flush();
            self.resync();
        }
    }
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
    // (a test's hook, as `netd`'s `FAULT`: the panic of a dynamic daemon ends in `libos.so`, DL8)
    if env.var(b"FAULT") == Some(&b"panic"[..]) {
        panic!("clockd: FAULT=panic");
    }
    let (Some(devmgr_ch), Some(registry)) = (
        env.handle(Role::ServiceDevmgr),
        env.handle(Role::ServiceRegistry),
    ) else {
        return 3;
    };
    // whoever waits for the clock to be set (`sessiond`, which starts the shell after) calls on `Ready`. The call is read first, so that the
    // caller lends its priority to all of what follows (DC1), and answered once the page holds the time
    let ready = env.handle(Role::Ready).and_then(|ch| {
        let w = sys::object_wait(
            ch,
            rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
            u64::MAX,
        );
        let mut b = [0u8; 4];
        let r = sys::channel_read(ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
        if w.status != 0 || r.status != 0 {
            // (never to be answered: closed, so the caller's call ends)
            sys::handle_close(ch);
            return None;
        }
        Some((ch, r.a3 as u64))
    });
    // claim the clock device (none: the service still runs, with quality Unset). The device manager answers or dies: no deadline, or a slow one
    // would leave the clock unset for as long as this service lives
    let mut rtc = false;
    if let Ok(req) = devmgr::encode_claim_rtc(1, 0) {
        let mut b = [0u8; 16];
        let mut hs = [0u64; 2];
        if let Ok((n, got)) = rt::rpc::call(devmgr_ch, &req, &[], &mut b, &mut hs, u64::MAX) {
            if got == 1 {
                if let Some((_, devmgr::Status::Ok)) = devmgr::decode_reply(&b[..n]) {
                    let me = sys::process_self().a1 as u64;
                    rtc = sys::process_map(me, hs[0], RTC_VA, 0, 4096, PF_R).status == 0;
                }
            }
        }
    }
    // the page and the clock object, from whoever gives the programs their views of them (absent: `Now` and `Set` alone)
    let page = env.handle(Role::Clock).and_then(|vmo| {
        let me = sys::process_self().a1 as u64;
        let mapped = sys::process_map(me, vmo, PAGE_VA, 0, 4096, 3).status == 0;
        // SAFETY: the page just mapped, readable and writable for the life of the process; `Page` is seven atomic words at its start.
        mapped.then(|| unsafe { &*(PAGE_VA as usize as *const Page) })
    });
    let clock = env.handle(Role::ClockStep).unwrap_or(0);
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    let pool = Limits::NONE;
    let mut d = Clockd {
        core: Core::new(
            p.a1 as u64,
            pool,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            30_000,
            rt::service::Frame::Clock,
        ),
        model: ClockModel::unset(),
        rtc,
        next_sync: 0,
        page,
        clock,
    };
    d.resync();
    // the page holds the time (or there is no device to have it from). With no page to say it in (refused for room), the call ends unanswered
    if let Some((ch, id)) = ready {
        if d.page.is_some() {
            sys::channel_reply(ch, id, b"r".as_ptr(), 1, core::ptr::null(), 0);
        }
        sys::handle_close(ch);
    }
    // publish `clock` (a published name is served as a listener: forwarded opens arrive on `mine`)
    let mut fs = rt::fs::Fs::new(registry);
    let c = sys::channel_create();
    if c.status != 0 {
        return 6;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    if fs.publish(b"clock", theirs).is_err() {
        return 7;
    }
    if d.core.add_conn(mine, svc::ROOT, Conn::Listener).is_none() {
        return 8;
    }
    say!("clockd: up, rtc={}", u8::from(rtc));
    service::run(&mut d)
}
