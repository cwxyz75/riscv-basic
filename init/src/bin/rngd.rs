//! `rngd`: the random service (S9 step 5). It claims the entropy device from the device manager, seeds a generator
//! with fast key erasure (`rngcore`) from what the device returns, reseeds it from the device from time to time, and serves
//! `/svc/random` (`proto::random`). It never makes bytes up.
//!
//! **Seeding is asynchronous (NR13).** The device read is a request on the queue whose answer is the queue's interrupt, an event on the service's own port, so
//! the one loop is never blocked by the device. A request that comes while the first seed is on its way waits in a list and is answered when the seed
//! arrives (`OP_READ`), or is answered `SEEDING` at once (`OP_READ_NOWAIT`). The device's own bound of `TIMEOUT` for an answer stays: it is the hardware's. A
//! device that is absent, or that does not answer or answers zeros, means the generator **cannot** be seeded: every request, those waiting included, is
//! answered `NOT_SEEDED` at once, and it keeps being (nothing will change). A reseed (after `RESEED_AFTER` bytes) is asked the same way and waited for by nobody:
//! the seeded generator serves meanwhile.
//!
//! **The device (IOMMU11; IOMMU-SPEC 9).** It is a `virtio-rng-pci` function behind the IOMMU, and `rngd` is its driver: `ClaimRng`
//! claims it for **the job `rngd` runs in**: its starter makes that job for `rngd` alone, starts it there, and connects it to the
//! manager with the connection bound to that job (`Connect` with a job, `proto::devmgr`), so the claim names no job and cannot name
//! another. That job pays for the domain and the two DMA pages, and the manager sets its finite limits on I/O-mapped pages and
//! vectors, so they bind the driver itself; `rngd` holds no handle to any job and cannot loosen them. The claim hands over a VMO over the BAR with the virtio structures, the domain with IO_MAP and IO_UNMAP only, the queue
//! page and the page the device fills (DMA VMOs), and the interrupt of its one queue. `rngd` maps the two pages **into the device's
//! domain itself**, read-write for the device, and programs the queue with the I/O addresses that came back; it never learns a
//! physical address. A read completes by the queue's interrupt. The manager is the device's supervisor: it keeps the domain's control
//! handle, and when `rngd`'s connection closes it turns bus mastering off, resets the function and destroys the domain.
//!
//! Handles: `ServiceDevmgr` (a connection bound to the job `rngd` runs in, to claim the device), `ServiceRegistry` (a connection with
//! PUBLISH, to publish `random`).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use proto::devmgr;
use proto::random as pr;
use proto::startup::Role;
use rngcore::gate::{Admit, Gate};
use rngcore::Drbg;
use rt::abi::signals;
use rt::abi::status::Status as Sys;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits;
use virtio::Transport;

/// Where the BAR and the two DMA pages are mapped in this process.
const BAR_VA: u64 = 0x600_0000;
const DMA_VA: u64 = 0x500_0000;
const PF_RW: u64 = 3;
const PAGE: u64 = 4096;
/// The largest BAR this driver maps (a virtio-rng-pci BAR is 16 KiB on QEMU).
const MAX_BAR: u64 = 1 << 20;
/// `iodomain_map`'s access: the device may read and write.
const IO_RW: u64 = 3;

const QUEUE_SIZE: u16 = 4;
/// The bytes the device fills: the second page (the first is the queue).
const DATA: usize = 4096;
/// How much one device read asks for.
const CHUNK: usize = 64;
/// Reseed from the device after this many bytes have been served.
const RESEED_AFTER: u64 = 1 << 20;
const TIMEOUT: u64 = 2000;
/// How long a reset may take to read back 0 (ticks).
const RESET_MS: u64 = 1000;

/// The BAR's registers, mapped at BAR_VA for `span` bytes: an access outside it, or not aligned, is not made (a read gives all
/// ones).
struct Bar {
    span: u64,
}

impl Bar {
    fn at(&self, off: u64, width: u64) -> Option<u64> {
        (off.is_multiple_of(width) && off.checked_add(width)? <= self.span).then_some(BAR_VA + off)
    }
}

impl virtio::Regs for Bar {
    fn read8(&self, off: u64) -> u8 {
        // SAFETY: BAR_VA maps the BAR VMO (`span` bytes, device memory) read-write for as long as the service runs (`app_main`),
        // and `at` gives an address only when the access lies inside it and is aligned.
        self.at(off, 1).map_or(u8::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u8)
        })
    }
    fn read16(&self, off: u64) -> u16 {
        // SAFETY: as `read8`.
        self.at(off, 2).map_or(u16::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u16)
        })
    }
    fn read32(&self, off: u64) -> u32 {
        // SAFETY: as `read8`.
        self.at(off, 4).map_or(u32::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u32)
        })
    }
    fn write8(&mut self, off: u64, v: u8) {
        if let Some(a) = self.at(off, 1) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u8, v) }
        }
    }
    fn write16(&mut self, off: u64, v: u16) {
        if let Some(a) = self.at(off, 2) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u16, v) }
        }
    }
    fn write32(&mut self, off: u64, v: u32) {
        if let Some(a) = self.at(off, 4) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u32, v) }
        }
    }
}

/// The queue page, mapped read-write at DMA_VA: every offset is kept inside it.
struct Rings;

impl Rings {
    fn at(off: u64) -> u64 {
        DMA_VA + (off % PAGE)
    }
}

impl virtio::Mem for Rings {
    fn read16(&self, off: u64) -> u16 {
        // SAFETY: `at` keeps the address inside the queue page mapped read-write at DMA_VA (`app_main`); the layout aligns it.
        unsafe { core::ptr::read_volatile(Self::at(off & !1) as *const u16) }
    }
    fn read32(&self, off: u64) -> u32 {
        // SAFETY: as `read16`.
        unsafe { core::ptr::read_volatile(Self::at(off & !3) as *const u32) }
    }
    fn write16(&mut self, off: u64, v: u16) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !1) as *mut u16, v) }
    }
    fn write32(&mut self, off: u64, v: u32) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !3) as *mut u32, v) }
    }
    fn write64(&mut self, off: u64, v: u64) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !7) as *mut u64, v) }
    }
}

fn dma_write(off: usize, b: &[u8]) {
    for (i, x) in b.iter().enumerate() {
        // SAFETY: DMA_VA maps the two DMA pages read-write (`claim_device`); callers stay inside them.
        unsafe { core::ptr::write_volatile((DMA_VA as usize + off + i) as *mut u8, *x) };
    }
}

fn dma_read(off: usize, out: &mut [u8]) {
    for (i, x) in out.iter_mut().enumerate() {
        // SAFETY: as in `dma_write`.
        *x = unsafe { core::ptr::read_volatile((DMA_VA as usize + off + i) as *const u8) };
    }
}

struct Device {
    t: virtio::PciTransport<Bar>,
    q: virtio::SplitQueue,
    /// The I/O addresses of the queue page and of the page the device fills (`iodomain_map`'s answers).
    queue_io: u64,
    data_io: u64,
    /// The interrupt of the queue, and its MSI-X entry.
    irq: u64,
    entry: u16,
    /// A request timed out: the queue's state is unknown, so the next read resets the device and starts clean.
    broken: bool,
    /// The descriptor of the request on the queue.
    head: u16,
}

impl Device {
    /// Reset the device and bring it up: the features (only those every driver requires), the queue with its vector, DRIVER_OK.
    fn init(&mut self) -> Result<(), i32> {
        self.broken = false;
        let until = sys::clock_get() + RESET_MS;
        self.t
            .reset(&mut || sys::clock_get() < until)
            .map_err(|_| 24)?;
        dma_write(0, &[0u8; DATA]);
        self.t.negotiate(0).map_err(|_| 21)?;
        // the device's size when it is smaller than ours (IOL4); a request is one descriptor, so one entry is the least
        let size = virtio::queue_size(QUEUE_SIZE, self.t.queue_max(0), 1).ok_or(23)?;
        self.q = virtio::SplitQueue::new(size, self.queue_io, PAGE).map_err(|_| 23)?;
        self.t
            .setup_queue(0, size, self.q.addresses(), self.entry)
            .map_err(|_| 23)?;
        self.t.driver_ok();
        Ok(())
    }

    /// Put a request for up to `CHUNK` bytes on the queue and tell the device; `false` if it could not be made (the device does not come up). The answer is the
    /// queue's interrupt: [`Device::finish`].
    fn start(&mut self) -> bool {
        if self.broken && self.init().is_err() {
            return false;
        }
        // one device-writable buffer
        let chain = [virtio::Buf {
            addr: self.data_io,
            len: CHUNK as u32,
            device_writes: true,
        }];
        let Ok(head) = self.q.add(&mut Rings, &chain, true) else {
            self.broken = true;
            return false;
        };
        self.head = head;
        self.t.notify(0);
        true
    }

    /// Look at the used ring after the queue's interrupt (acknowledged first, so that one that comes after the look is not lost): the bytes the device wrote, or
    /// `Pending` for an interrupt that is not for the request (a stale one), or `Failed` for a ring that is not as it should be (the next `start` resets the
    /// device).
    fn finish(&mut self, out: &mut [u8; CHUNK]) -> Finish {
        sys::interrupt_ack(self.irq);
        match self.q.take_used(&Rings) {
            Ok(Some((id, len))) if id == self.head => {
                let n = (len as usize).min(CHUNK);
                dma_read(DATA, &mut out[..n]);
                // what the device wrote is not kept in the DMA page
                dma_write(DATA, &[0u8; CHUNK]);
                Finish::Done(n)
            }
            Ok(None) => Finish::Pending,
            Ok(Some(_)) | Err(_) => {
                self.broken = true;
                Finish::Failed
            }
        }
    }
}

enum Finish {
    Done(usize),
    Pending,
    Failed,
}

/// What a connection of this service is.
enum Conn {
    /// The published name's listener: forwarded opens arrive here.
    Listener,
    /// A client, by a number of its own (a connection's key may be used again after it ends: a held read names the client it came from, not only the key).
    Client(u64),
}

/// The reads one client may have held for the seed.
const MAX_HELD: usize = 8;

/// The port key of the device's interrupt (the top bit set, as keys of a server's own are).
const KEY_IRQ: u64 = 1 << 63;

struct Rngd {
    core: Core<Conn>,
    drbg: Drbg,
    dev: Option<Device>,
    served: u64,
    /// The time (`sys::clock_get`) the device's answer is due by, while a read is on its queue.
    inflight: Option<u64>,
    /// What a read gets, by whether the generator has its seed (`rngcore::gate`).
    gate: Gate,
    /// Reads that came before the seed and wait for it (`OP_READ`).
    waiting: Vec<Waiting>,
    /// Clients so far (the number of the next).
    clients: u64,
    /// The first seed was asked for again after a failure.
    retried: bool,
}

/// A read that waits for the seed.
struct Waiting {
    rq: Req,
    /// The client that asked.
    client: u64,
    txid: u32,
    n: usize,
}

impl Rngd {
    /// Ask the device for 64 bytes unless a read is already out. `false` if there is no device that can be asked.
    fn begin_pull(&mut self) -> bool {
        if self.inflight.is_some() {
            return true;
        }
        let Some(dev) = self.dev.as_mut() else {
            return false;
        };
        if !dev.start() {
            return false;
        }
        self.inflight = Some(sys::clock_get() + TIMEOUT);
        true
    }

    /// The queue's interrupt: take what the device wrote and mix it in.
    fn pulled(&mut self) {
        if self.inflight.is_none() {
            // (a stale interrupt: acknowledged, nothing asked)
            if let Some(dev) = self.dev.as_ref() {
                sys::interrupt_ack(dev.irq);
            }
            return;
        }
        let Some(dev) = self.dev.as_mut() else {
            return;
        };
        let mut buf = [0u8; CHUNK];
        match dev.finish(&mut buf) {
            Finish::Pending => {}
            Finish::Done(n) => {
                self.inflight = None;
                // an all-zero block is not entropy (a stuck device): it is not counted
                if n > 0 && buf[..n].iter().any(|&b| b != 0) {
                    self.drbg.reseed(&buf[..n]);
                    buf.fill(0);
                    if self.drbg.is_seeded() {
                        self.seeded();
                    } else if !self.begin_pull() {
                        self.pull_failed();
                    }
                } else {
                    self.pull_failed();
                }
            }
            Finish::Failed => {
                self.inflight = None;
                self.pull_failed();
            }
        }
    }

    /// The generator is seeded: the reads that waited are answered.
    fn seeded(&mut self) {
        if !self.gate.seeded() {
            return; // (a reseed: nothing waited)
        }
        let waiting = core::mem::take(&mut self.waiting);
        for w in waiting {
            // (a client that ended while it waited has nothing to be told; one whose key is another's now is not told either)
            if matches!(self.core.conn(w.rq.key), Some(Conn::Client(c)) if *c == w.client) {
                self.serve(w.rq, w.txid, w.n);
            }
        }
    }

    /// A read of the device failed. Before the first seed that is the end of hope for it: the reads that waited, and every later one, get `NOT_SEEDED`. After it,
    /// the generator goes on with what it has.
    fn pull_failed(&mut self) {
        if self.gate.admit(true) == Admit::Serve {
            return;
        }
        // one more ask, after the device is reset, before giving up for the boot (a device slow at boot): an event of the port again, not a poll
        if !self.retried {
            self.retried = true;
            if let Some(dev) = self.dev.as_mut() {
                dev.broken = true;
            }
            if self.begin_pull() {
                return;
            }
        }
        if !self.gate.failed() {
            return;
        }
        for w in core::mem::take(&mut self.waiting) {
            if matches!(self.core.conn(w.rq.key), Some(Conn::Client(c)) if *c == w.client) {
                self.reply_status(w.rq, w.txid, pr::status::NOT_SEEDED);
            }
        }
    }

    /// A reply with `status` and no bytes.
    fn reply_status(&mut self, rq: Req, txid: u32, status: i32) {
        match pr::try_encode_reply(txid, status, &[], &mut proto::reserve_exact) {
            Some(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            None => self.core.close_conn(rq.key),
        }
    }

    /// Answer a read from the seeded generator. (The buffer and the reply are built without an abort: a refusal is NO_MEMORY, or the end of this connection if
    /// not even that fits.)
    fn serve(&mut self, rq: Req, txid: u32, n: usize) {
        let mut out: Vec<u8> = Vec::new();
        let reply = if out.try_reserve_exact(n).is_err() {
            pr::try_encode_reply(txid, pr::status::NO_MEMORY, &[], &mut proto::reserve_exact)
        } else {
            out.resize(n, 0);
            let r = if self.drbg.fill(&mut out) {
                self.served += n as u64;
                pr::try_encode_reply(txid, pr::status::OK, &out, &mut proto::reserve_exact)
            } else {
                pr::try_encode_reply(txid, pr::status::NOT_SEEDED, &[], &mut proto::reserve_exact)
            };
            out.fill(0);
            r
        };
        match reply {
            Some(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            None => self.core.close_conn(rq.key),
        }
    }
}

impl Service for Rngd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        if matches!(self.core.conn(key), Some(Conn::Listener)) {
            // a forwarded Open: the client's endpoint becomes a connection in an account of its own
            let ok = proto::file::decode_request(msg)
                .is_ok_and(|r| r.op == proto::file::op::OPEN && r.payload.is_empty())
                && hs.len() == 1;
            if !ok {
                for &h in hs {
                    sys::handle_close(h);
                }
                return;
            }
            let limits = Limits::NONE;
            let Ok(account) = self.core.open_account(svc::ROOT, limits) else {
                sys::handle_close(hs[0]);
                return;
            };
            self.clients += 1;
            if self
                .core
                .add_conn(hs[0], account, Conn::Client(self.clients))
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
        let (txid, n) = match pr::decode_request(msg) {
            Ok(x) => x,
            Err(Some(t)) => {
                match pr::try_encode_reply(
                    t,
                    pr::status::BAD_REQUEST,
                    &[],
                    &mut proto::reserve_exact,
                ) {
                    Some(b) => {
                        let _ = self.core.reply(rq, b, None);
                    }
                    None => self.core.close_conn(key),
                }
                return;
            }
            Err(None) => return self.core.violation(key),
        };
        // a reseed is asked for in the background: nobody waits for it, and the seeded generator serves meanwhile
        if self.served >= RESEED_AFTER && self.gate.admit(true) == Admit::Serve {
            self.served = 0;
            self.begin_pull();
        }
        let client = match self.core.conn(key) {
            Some(Conn::Client(c)) => *c,
            _ => return,
        };
        match self.gate.admit(pr::is_nowait(msg)) {
            Admit::Serve => self.serve(rq, txid, n),
            Admit::Cannot => self.reply_status(rq, txid, pr::status::NOT_SEEDED),
            Admit::NotYet => self.reply_status(rq, txid, pr::status::SEEDING),
            Admit::Hold if self.waiting.try_reserve(1).is_err() => {
                self.reply_status(rq, txid, pr::status::NO_MEMORY)
            }
            // (a client that holds `MAX_HELD` reads already is not served more: no one's reads fill the heap while the seed is on its way)
            Admit::Hold
                if self.waiting.iter().filter(|w| w.client == client).count() >= MAX_HELD =>
            {
                self.reply_status(rq, txid, pr::status::NO_MEMORY)
            }
            Admit::Hold => self.waiting.push(Waiting {
                rq,
                client,
                txid,
                n,
            }),
        }
    }

    /// The device's interrupt.
    fn other_event(&mut self, key: u64, _observed: u32) {
        if key == KEY_IRQ {
            self.pulled();
        }
    }

    /// The device's answer is due by a time: the loop wakes then.
    fn next_deadline(&mut self) -> Option<u64> {
        self.inflight
    }

    /// A read the device never answered (its own bound, `TIMEOUT`): the queue's state is unknown, so the device is reset at the next read.
    fn tick(&mut self) {
        if self.inflight.is_some_and(|d| sys::clock_get() >= d) {
            self.inflight = None;
            if let Some(dev) = self.dev.as_mut() {
                dev.broken = true;
            }
            self.pull_failed();
        }
    }

    fn closed(&mut self, _conn: Conn) {}
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(devmgr_ch), Some(registry)) = (
        env.handle(Role::ServiceDevmgr),
        env.handle(Role::ServiceRegistry),
    ) else {
        return 3;
    };
    // claim the entropy device (none: the service still runs and answers NOT_SEEDED)
    let dev = claim_device(devmgr_ch);
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    let pool = Limits::NONE;
    let mut d = Rngd {
        core: Core::new(
            p.a1 as u64,
            pool,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            30_000,
            rt::service::Frame::Random,
        ),
        drbg: Drbg::new(),
        dev,
        served: 0,
        inflight: None,
        gate: Gate::new(false),
        waiting: Vec::new(),
        clients: 0,
        retried: false,
    };
    // the device's interrupt is an event of the port, and the first read is asked for now; the service publishes at once and answers when the seed comes
    if let Some(dev) = d.dev.as_ref() {
        if sys::port_bind(d.core.port(), dev.irq, signals::INTERRUPT, KEY_IRQ).status != 0 {
            d.dev = None;
        }
    }
    if d.begin_pull() {
        d.gate = Gate::new(true);
    }
    // publish `random`
    let mut fs = rt::fs::Fs::new(registry);
    let c = sys::channel_create();
    if c.status != 0 {
        return 6;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    if fs.publish(b"random", theirs).is_err() {
        return 7;
    }
    // (a published name is served as a listener: forwarded opens arrive on `mine`; each becomes a connection)
    if d.core.add_conn(mine, svc::ROOT, Conn::Listener).is_none() {
        return 8;
    }
    rt::println!(
        "rngd: up, seeding={}",
        u8::from(d.gate.admit(true) != Admit::Cannot)
    );
    let _ = Sys::Ok;
    service::run(&mut d)
}

/// Claim the entropy device on our bound connection (for the job we run in) and bring it up; `None` if there is none or it does not
/// work.
fn claim_device(devmgr_ch: u64) -> Option<Device> {
    let req = devmgr::encode_claim_rng(1, 0);
    if sys::channel_write(devmgr_ch, req.as_ptr(), req.len(), core::ptr::null(), 0).status != 0 {
        return None;
    }
    let read = |b: &mut [u8], hs: &mut [u64]| {
        let w = sys::object_wait(devmgr_ch, signals::READABLE, sys::clock_get() + 3000);
        if w.status != 0 {
            return None;
        }
        let r = sys::channel_read(
            devmgr_ch,
            b.as_mut_ptr(),
            b.len(),
            hs.as_mut_ptr(),
            hs.len(),
        );
        (r.status == 0).then_some((r.a1, r.a2))
    };
    let mut b = [0u8; devmgr::MAX_CLAIM_REPLY];
    let mut hs = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
    let (n, nh) = read(&mut b, &mut hs)?;
    let close = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    let c = match devmgr::decode_claim_pci_reply(&b[..n]) {
        Some((1, devmgr::Status::Ok, Some(c)))
            if nh == c.handles()
                && c.dma_pages.len() == 2
                && (c.vendor, c.device) == (0x1af4, 0x1044) =>
        {
            c
        }
        _ => {
            close(&hs[..nh]);
            return None;
        }
    };
    // (the device starts only once the manager says bus mastering is on)
    let mut s = [0u8; 16];
    match read(&mut s, &mut []) {
        Some((n, 0)) if devmgr::decode_claim_pci_started(&s[..n]) == Some(1) => {}
        _ => {
            close(&hs[..nh]);
            return None;
        }
    }
    let up = (|| -> Option<Device> {
        let (bar, dom, queue, data) = (hs[0], hs[1], hs[2], hs[3]);
        let (irq_at, entry) = c.irq(0)?;
        let irq = hs[irq_at];
        if c.bar_bytes == 0 || c.bar_bytes > MAX_BAR || !c.bar_bytes.is_multiple_of(PAGE) {
            return None;
        }
        let me = sys::process_self().a1 as u64;
        let mapped = sys::process_map(me, bar, BAR_VA, 0, c.bar_bytes, PF_RW).status == 0
            && sys::process_map(me, queue, DMA_VA, 0, PAGE, PF_RW).status == 0
            && sys::process_map(me, data, DMA_VA + PAGE, 0, PAGE, PF_RW).status == 0;
        if !mapped {
            return None;
        }
        // the two pages go into the device's domain here, read-write for the device, at addresses the kernel chooses
        let (q_io, d_io) = (
            sys::iodomain_map(dom, queue, 0, 1, IO_RW),
            sys::iodomain_map(dom, data, 0, 1, IO_RW),
        );
        if q_io.status != 0 || d_io.status != 0 {
            return None;
        }
        let t = virtio::PciTransport::new(
            Bar { span: c.bar_bytes },
            virtio::PciLocations {
                common: u64::from(c.common.0),
                notify: u64::from(c.notify.0),
                notify_len: u64::from(c.notify.1),
                notify_multiplier: c.notify_multiplier,
                isr: u64::from(c.isr.0),
                device: (c.device_cfg.1 != 0)
                    .then(|| (u64::from(c.device_cfg.0), u64::from(c.device_cfg.1))),
            },
        );
        let mut d = Device {
            t,
            q: virtio::SplitQueue::new(QUEUE_SIZE, q_io.a1 as u64, PAGE).ok()?,
            queue_io: q_io.a1 as u64,
            data_io: d_io.a1 as u64,
            irq,
            entry,
            broken: false,
            head: 0,
        };
        d.init().ok()?;
        Some(d)
    })();
    if up.is_none() {
        // a claim we cannot use goes back at once: the connection's end releases it (the function reset, the domain destroyed with
        // whatever was mapped in it), then our mappings and handles go, so nothing stays charged to the job
        sys::handle_close(devmgr_ch);
        let me = sys::process_self().a1 as u64;
        for va in [BAR_VA, DMA_VA, DMA_VA + PAGE] {
            sys::process_unmap(me, va);
        }
        sys::handle_close(me);
        close(&hs[..nh]);
    }
    up
}
