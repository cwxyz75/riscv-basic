//! `netsup`: the network stack's supervisor (S8, NET-SPEC 4.2 and 9). It holds everything that must outlive a child
//! (work item T42's rule): the device claim, its three DMA VMOs (the receive pool, the transmit pool, the virtqueue pages), the ring
//! VMO, and starts and restarts the driver `netdrv` (and, in the full system, `netd` and `dhcpc`) under the
//! restart-intensity policy of `supervise`.
//!
//! Startup: `ServiceDevmgr` (a connection to the device manager: the claim lives as long as this connection), `BootImage` (to find
//! the programs), `Job` (MANAGE: the job it makes the **driver's job** under) and, in `stackless` mode (the self-tests act as the
//! stack), `ServiceInit`: the channel on which the stack-side handles are handed to whoever started us.
//!
//! **The device (IOMMU11; IOMMU-SPEC 4.1, 9, 10; NET-SPEC and NET-DESIGN, amendments of 2026-11-25).** The network function is a
//! `virtio-net-pci` function behind the IOMMU. `netsup` makes the driver's job (a child of `Job`), and claims the function for it
//! (`ClaimNet`): the job pays for the device's domain and the three DMA VMOs, and carries the finite I/O limits the manager sets.
//! It is the network device's **supervisor**: it keeps the domain's control handle (destroy, faults) and the interrupt handles, and
//! **maps nothing** into the domain. The driver is given a duplicate of the domain with IO_MAP and IO_UNMAP only, the receive pool
//! and the queue memory with `DMA`, READ and WRITE, the **transmit pool with `DMA` and READ but no WRITE** (so it can only map it
//! read-only for the device: a device can never be made to overwrite frames the stack is sending), duplicates of the three
//! interrupts, and maps the buffers itself. **A killed driver's domain is destroyed and made anew**: before every driver after the
//! first, `netsup` re-claims the function (`ReclaimNet`: the manager, which alone holds configuration space, turns MSI-X and bus
//! mastering off, resets the function and destroys the old domain, then makes a new one and grants the vectors afresh), so nothing
//! is mapped once and kept across driver lifetimes; the pools themselves (the VMOs and their contents) survive.
//!
//! The stack-side handles (what `netd` gets): the ring VMO, the receive pool **read-only and without the DMA right**, the
//! transmit pool read-write without it and the stack's end of the driver control channel (which also carries the doorbell, NET-SPEC 5.5). The stack
//! never learns a physical address, nor an I/O one, and cannot map a pool for the device.
//!
//! `stackless rig` (a test-only mode, for `net_device_cannot_write_the_transmit_pool`): no driver is started; whoever started us is
//! handed exactly the device-side handles a driver gets (and the stack's two pool views), and plays the driver; the device's faults
//! are read here, with the control handle, and passed on to it as `fault` messages.
//!
//! **Allocations** (FA9, OD422). Up to `##NETSUP up` this is start-up: a refusal of the heap aborts, and what a restart can use again (the driver's
//! argument, the environment entries) is built there once. After it a refusal for room (the heap, or the kernel's `NoMemory` / `Quota`) fails the
//! one restart it was for: the child is recorded **down: restart refused for memory** (said on the console and in the status reply), the supervisor
//! goes on, and nothing tries again by itself (CONCURRENCY rule 4). The restart is made when something asks for it: the supervisor's own next
//! restart of that child for another reason, or `Restart` on the control channel.
#![no_std]
#![no_main]

use core::cell::{Cell, RefCell};
use falloc::{try_format, FString, FVec, NoMemory, OrAbort};
use netring::{ctl, state};
use proto::devmgr::{self, PciClaim, Status as DStatus};
use proto::startup::{Role, Startup};
use rt::abi::rights::{DomainRights, Rights, VmoRights};
use rt::abi::signals;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use supervise::wait::{woken, Woken};
use supervise::{Action, Policy, Supervisor};

#[path = "../netshm.rs"]
mod netshm;
use netshm::Shm;
#[path = "../refusal.rs"]
mod refusal;
use refusal::{refused, Fail, Handles};

const PF_RW: u64 = 3;
const RING_VA: u64 = 0x510_0000;

fn dup(h: u64, rights: Rights, code: i32) -> Result<u64, Fail> {
    let r = sys::handle_duplicate(h, rights.0);
    if r.status != 0 {
        return Err(refused(r.status, code));
    }
    Ok(r.a1 as u64)
}

fn read_bin(bi: u64, name: &[u8]) -> Option<rt::spawn::ImageRef> {
    rt::spawn::boot_entry(bi, name)
}

/// The device's handles of the current claim (new at every re-claim): the BAR VMO, the domain's control handle, the interrupts (in
/// the claim's order: the configuration change, receive, transmit).
struct Device {
    bar: u64,
    domain: u64,
    irqs: [u64; 3],
    /// No driver has been started on this claim yet (a driver after it needs a re-claim first).
    fresh: bool,
}

/// What the re-claims did, for `Status` (the self-tests' check of the device side of a restart).
#[derive(Default, Clone, Copy)]
struct ReclaimStats {
    reclaims: u32,
    /// The driver job's I/O-mapped pages just after the last re-claim, before the new driver mapped anything: the old domain was
    /// destroyed with the dead driver's mappings, so this is 0.
    io_pages_after: u64,
}

/// Everything held across child lifetimes.
struct Held {
    /// The manager's connection (the claim lives as long as it).
    devmgr: u64,
    /// The driver's job: devmgr limits it and charges it the domain and the DMA VMOs; the driver runs in it.
    drv_job: u64,
    /// The stack's job (OD406: no limit of its own; its parent's bound it): the stack runs in it and is given a duplicate with INSPECT only
    /// (`Role::OwnJob`), from which it reads the room it has and derives its memory budget (KLIM9). 0 with no stack (`stackless`).
    netd_job: Cell<u64>,
    /// What the stack's job is made with, again for each start of the stack: a restarted stack reads a job whose room the dead one's pages
    /// no longer take (its pool is the same as the first's).
    netd_limits: sys::Limits,
    /// Set once the stack has been started: the next start makes a new job.
    restarts_of_netd: Cell<bool>,
    /// The job it is made under.
    parent_job: u64,
    /// The claim's layout (`claim_arg` is its encoding; its DMA sizes are the first claim's).
    claim: devmgr::PciClaim,
    dev: RefCell<Device>,
    stats: Cell<ReclaimStats>,
    /// The function was given back for good (`release_device`).
    released: Cell<bool>,
    rx: u64,
    tx: u64,
    q: u64,
    ring: u64,
    /// The configuration blob (one page): netd's interface half and dhcpc's lease half.
    blob: u64,
    /// The next driver generation (the supervisor gives it; the driver never takes one from shared memory).
    next_gen: core::cell::Cell<u64>,
    /// A deliberate fault for the negative-control tests (`FAULT=name` in our own environment), passed to the children.
    /// `FAULT=name`, built at start-up.
    fault: Option<FVec<u8>>,
    /// The environment entries that give `netd` its TCP secret and say where it came from (`SECRET=<32 hex>`,
    /// `SECRET_SRC=rngd|standin`); none in the stackless mode, where there is no `netd`.
    secret: Option<Secret>,
    /// The driver's claim argument, built at start-up.
    claim_arg: FVec<u8>,
    #[allow(dead_code)] // (read by the status and flight-recorder code of the full supervisor)
    shm: Shm,
}

/// A running child: its process handle.
struct Child {
    proc: Option<u64>,
    /// Which incarnation: the port key of its exit event carries it, so a late event of a killed predecessor is ignored.
    seq: u64,
    name: &'static str,
    restarts: u32,
    last_exit: i32,
    /// The last restart was refused for memory and none has been made since.
    refused: bool,
}

impl Child {
    fn new(name: &'static str) -> Child {
        Child {
            proc: None,
            seq: 0,
            name,
            restarts: 0,
            last_exit: 0,
            refused: false,
        }
    }

    /// A restart was refused for memory: say so, once.
    fn refuse(&mut self) {
        if !core::mem::replace(&mut self.refused, true) {
            rt::println!(
                "##NETSUP child={} down: restart refused for memory",
                self.name
            );
        }
    }

    /// Kill the running process, if there is one, and wait for it.
    fn kill(&mut self) {
        if let Some(p) = self.proc.take() {
            sys::process_kill(p, -1);
            let _ = sys::object_wait(p, signals::TERMINATED, sys::clock_get() + 2000);
            sys::handle_close(p);
        }
    }
}

/// Send `req` with a duplicate of the driver's job, and read the claim reply and then the message that says bus mastering is on:
/// the claim and its handles. Exit codes 10 to 15 (13 NoDevice, 14 Busy).
/// The transaction id of the next request to the manager (each its own, so a late reply can never be taken for another's).
static TXID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

fn next_txid() -> u32 {
    TXID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// The handles of a claim's reply.
type ClaimHandles = ([u64; rt::abi::limits::MAX_MSG_HANDLES], usize);

fn claim_request(
    chan: u64,
    job: u64,
    txid: u32,
    req: &[u8],
) -> Result<(PciClaim, ClaimHandles), Fail> {
    let j = dup(job, Rights::SAME, 10)?;
    let w = sys::channel_write(chan, req.as_ptr(), req.len(), &j, 1);
    if w.status != 0 {
        sys::handle_close(j);
        return Err(refused(w.status, 10));
    }
    // the next message of `txid`'s: a late one of an earlier request (one that was given up on) is dropped, its handles closed
    let read = |buf: &mut [u8], hs: &mut [u64]| {
        let until = sys::clock_get() + 5000;
        loop {
            let w = sys::object_wait(chan, signals::READABLE, until);
            if w.status != 0 {
                return Err(refused(w.status, 11));
            }
            let r = sys::channel_read(chan, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len());
            if r.status != 0 {
                return Err(refused(r.status, 12));
            }
            if r.a1 >= 4 && buf[..4] == txid.to_le_bytes() {
                return Ok((r.a1, r.a2));
            }
            for &h in &hs[..r.a2] {
                sys::handle_close(h);
            }
        }
    };
    let mut buf = [0u8; devmgr::MAX_CLAIM_REPLY];
    let mut hs = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
    let (n, nh) = read(&mut buf, &mut hs)?;
    let close = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    let c = match devmgr::decode_claim_pci_reply(&buf[..n]) {
        Ok((t, DStatus::Ok, Some(c))) if t == txid && nh == c.handles() => c,
        Ok((t, DStatus::NoDevice, _)) if t == txid => return Err(Fail::Code(13)),
        Ok((t, DStatus::Busy, _)) if t == txid => return Err(Fail::Code(14)),
        Ok((t, DStatus::NoMemory | DStatus::Quota, _)) if t == txid => return Err(Fail::Room),
        Err(devmgr::DecodeError::NoMemory) => {
            close(&hs[..nh]);
            // (the message that follows a claim is dropped by the next request's read)
            return Err(Fail::Heap);
        }
        _ => {
            close(&hs[..nh]);
            return Err(Fail::Code(15));
        }
    };
    // the device may start once the manager says bus mastering is on (IOMMU-SPEC 9 step 6)
    let mut b = [0u8; 16];
    match read(&mut b, &mut []) {
        Ok((n, 0)) if devmgr::decode_claim_pci_started(&b[..n]) == Some(txid) => Ok((c, (hs, nh))),
        r => {
            close(&hs[..nh]);
            Err(match r {
                Err(e) if e.is_refusal() => e,
                _ => Fail::Code(15),
            })
        }
    }
}

/// The first claim: the layout, the device's handles, and the DMA VMOs (queue memory, receive pool, transmit pool).
fn claim(chan: u64, job: u64) -> Result<(PciClaim, Device, [u64; 3]), Fail> {
    let txid = next_txid();
    let (c, (hs, nh)) = claim_request(chan, job, txid, &devmgr::encode_claim_net(txid, 0)?)?;
    let n = c.dma_pages.len();
    if n != 3 || c.irqs.len() != 3 || nh != 8 {
        for &h in &hs[..nh] {
            sys::handle_close(h);
        }
        return Err(Fail::Code(15));
    }
    let dma = [
        hs[2 + devmgr::NET_DMA_QUEUE],
        hs[2 + devmgr::NET_DMA_RX],
        hs[2 + devmgr::NET_DMA_TX],
    ];
    Ok((
        c,
        Device {
            bar: hs[0],
            domain: hs[1],
            irqs: [hs[2 + n], hs[3 + n], hs[4 + n]],
            fresh: true,
        },
        dma,
    ))
}

/// A re-claim before a new driver (IOMMU-SPEC 10.2 and 10.4): the manager resets the function and destroys the dead driver's
/// domain, then makes a new one with new grants; our old handles to the device are closed and the new ones kept. It is made as soon
/// as a driver dies (IOMMU-SPEC 10.2: the device is quiet and the dead driver's mappings gone before any backoff), and before any
/// driver start on a claim another driver already used. A failure leaves the network down (`release_device`: the connection, and
/// with it whatever the manager holds for us, goes).
fn reclaim(h: &Held) -> Result<(), Fail> {
    if h.released.get() {
        return Err(Fail::Code(16));
    }
    let txid = next_txid();
    let (c, (hs, nh)) = claim_request(
        h.devmgr,
        h.drv_job,
        txid,
        &devmgr::encode_reclaim_net(txid, 0)?,
    )?;
    if !c.dma_pages.is_empty() || c.irqs.len() != 3 || nh != 5 {
        for &x in &hs[..nh] {
            sys::handle_close(x);
        }
        return Err(Fail::Code(15));
    }
    let mut d = h.dev.borrow_mut();
    for x in [d.bar, d.domain].into_iter().chain(d.irqs) {
        sys::handle_close(x);
    }
    *d = Device {
        bar: hs[0],
        domain: hs[1],
        irqs: [hs[2], hs[3], hs[4]],
        fresh: true,
    };
    let mut st = h.stats.get();
    st.reclaims += 1;
    st.io_pages_after = sys::job_usage(h.drv_job, sys::Reading::IoPages).a1 as u64;
    h.stats.set(st);
    Ok(())
}

/// The network is down for good: give the function back (closing the manager's connection releases the claim: bus mastering off, the
/// function reset, the domain destroyed) and drop our device handles and DMA VMOs, so the driver job's charge returns. Idempotent.
fn release_device(h: &Held) {
    if h.released.replace(true) {
        return;
    }
    sys::handle_close(h.devmgr);
    let d = h.dev.borrow();
    for x in [d.bar, d.domain].into_iter().chain(d.irqs) {
        sys::handle_close(x);
    }
    for x in [h.q, h.rx, h.tx] {
        sys::handle_close(x);
    }
}

/// The device-side handles a driver gets, in the order of `DRIVER_ROLES` (see the header comment), each with TRANSFER so it can
/// travel in a startup message.
fn driver_handles(h: &Held) -> Result<Handles, Fail> {
    if h.released.get() {
        return Err(Fail::Code(22));
    }
    let d = h.dev.borrow();
    let t = Rights::TRANSFER;
    // (INSPECT on the queue and the pools: the driver checks their sizes, `object_get_info`'s VMO topic, AC5)
    let i = Rights::INSPECT;
    let want = [
        (
            d.bar,
            Rights::READ
                .union(Rights::WRITE)
                .union(VmoRights::MAP.rights())
                .union(t),
        ),
        (
            d.domain,
            DomainRights::IO_MAP
                .rights()
                .union(DomainRights::IO_UNMAP.rights())
                .union(t),
        ),
        (
            h.q,
            VmoRights::DMA
                .rights()
                .union(Rights::READ)
                .union(Rights::WRITE)
                .union(VmoRights::MAP.rights())
                .union(t)
                .union(i),
        ),
        (
            h.rx,
            VmoRights::DMA
                .rights()
                .union(Rights::READ)
                .union(Rights::WRITE)
                .union(t)
                .union(i),
        ),
        // the transmit pool read-only for the device: no WRITE (IO4), and no MAP (the driver never maps a pool)
        (
            h.tx,
            VmoRights::DMA
                .rights()
                .union(Rights::READ)
                .union(t)
                .union(i),
        ),
        (d.irqs[0], Rights::WAIT.union(Rights::MANAGE).union(t)),
        (d.irqs[1], Rights::WAIT.union(Rights::MANAGE).union(t)),
        (d.irqs[2], Rights::WAIT.union(Rights::MANAGE).union(t)),
    ];
    let mut v = Handles::new();
    for (x, r) in want {
        v.push(dup(x, r, 22)?);
    }
    Ok(v)
}

/// The roles of `driver_handles`.
const DRIVER_ROLES: [Role; 8] = [
    Role::NetMmio,
    Role::DeviceDomain,
    Role::NetQueueDma,
    Role::NetRxDma,
    Role::NetTxDma,
    Role::DeviceIrqConfig,
    Role::DeviceIrqQueue(0),
    Role::DeviceIrqQueue(1),
];

/// Start the driver on a fresh control channel; returns its process handle and the stack's end of the channel.
fn spawn_driver(h: &Held, image: rt::spawn::ImageRef) -> Result<(u64, u64), Fail> {
    // a driver after the first gets the function afresh: the dead one's domain goes, and a new one is made (OD166 point 2)
    if !h.dev.borrow().fresh {
        if let Err(e) = reclaim(h) {
            rt::println!("##NETSUP re-claim failed ({e:?})");
            return Err(e);
        }
    }
    let mut handles = driver_handles(h)?;
    let pair = sys::channel_create();
    if pair.status != 0 {
        return Err(refused(pair.status, 20));
    }
    let (drv_end, stack_end) = (pair.a1 as u64, pair.a2 as u64);
    let mut ours = Handles::new();
    ours.push(stack_end);
    let mut roles = [(Role::NetRing, 0u32); 10];
    for (slot, (i, role)) in roles.iter_mut().zip(DRIVER_ROLES.into_iter().enumerate()) {
        *slot = (role, i as u32);
    }
    let at = handles.push(drv_end);
    roles[8] = (Role::NetCtl, at);
    let at = handles.push(dup(h.ring, Rights::SAME, 22)?);
    roles[9] = (Role::NetRing, at);
    let g = h.next_gen.get();
    h.next_gen.set(g + 1);
    let mut s = Startup::of(&[b"netdrv", &h.claim_arg], &roles)?;
    if let Some(e) = &h.fault {
        s.push_env(e)?;
    }
    let mut gen = FString::new();
    try_format!(&mut gen, "GEN={g}")?;
    s.push_env(gen.as_bytes())?;
    let bytes = encode(&s)?;
    // in the driver's job: the device's domain and buffers are charged to it, under the limits the manager set (and, as before, our
    // debug resource goes with it: the driver says on the console that it is up)
    let (hs, n) = handles.give();
    let r = image.spawn_in(&bytes, &hs[..n], h.drv_job);
    h.dev.borrow_mut().fresh = false;
    match r {
        Ok(p) => {
            ours.give();
            Ok((p, stack_end))
        }
        Err(e) => {
            rt::println!("##NETSUP cannot start netdrv: {e:?}");
            Err(refusal::spawn_failed(e, 23))
        }
    }
}

fn encode(s: &Startup) -> Result<FVec<u8>, Fail> {
    s.encode_inline().map_err(|e| match e {
        proto::startup::StartupError::NoMemory => Fail::Heap,
        _ => Fail::Code(21),
    })
}

/// The stack-side handles, in the order `[ring, rx pool (read-only), tx pool, ctl]` (the doorbells are bits of the control channel, NET-SPEC 5.5).
/// `ctl_end` is taken, whatever happens.
fn stack_handles(h: &Held, ctl_end: u64) -> Result<Handles, Fail> {
    let ro = Rights::READ
        .union(VmoRights::MAP.rights())
        .union(Rights::TRANSFER)
        .union(Rights::INSPECT);
    let rw = ro.union(Rights::WRITE);
    let mut end = Handles::new();
    end.push(ctl_end);
    let mut v = Handles::new();
    v.push(dup(h.ring, Rights::SAME, 24)?);
    v.push(dup(h.rx, ro, 24)?);
    v.push(dup(h.tx, rw, 24)?);
    end.give();
    v.push(ctl_end);
    Ok(v)
}

/// The exit code for a wait that failed (WN7).
const EXIT_WAIT: i32 = 30;

/// A wait failed: said, and the code the supervisor ends with. The wait cannot be refused (WN3), so this is a defect, and the next wait would fail
/// the same way at once.
fn wait_failed(status: i32) -> i32 {
    rt::println!("##NETSUP a wait failed: status {status}");
    EXIT_WAIT
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(devmgr_ch), Some(bi), Some(job)) = (
        env.handle(Role::ServiceDevmgr),
        env.handle(Role::BootImage),
        env.handle(Role::Job),
    ) else {
        return 3;
    };
    let stackless = env
        .startup
        .args
        .get(1)
        .is_some_and(|a| a.as_slice() == b"stackless");
    let rig = stackless
        && env
            .startup
            .args
            .get(2)
            .is_some_and(|a| a.as_slice() == b"rig");
    let parent = env.handle(Role::ServiceInit);
    let want_dhcp = !env
        .startup
        .args
        .iter()
        .skip(1)
        .any(|a| a.as_slice() == b"nodhcp");

    // the driver's job: the device is claimed for it (it pays, and the manager sets its I/O limits) and the driver runs in it
    let drv_job = sys::job_create(job, &sys::NO_LIMITS);
    if drv_job.status != 0 {
        return 29;
    }
    let drv_job = drv_job.a1 as u64;
    let mut netd_limits = sys::NO_LIMITS;
    let netd_job = if stackless {
        0
    } else {
        // `NETD_PAGES=<n>` in our environment limits netd's job to n pages (the suite's way to give the stack a small memory budget: netd
        // takes its stream pool from the job's room)
        let limits = &mut netd_limits;
        if let Some(n) = env
            .var(b"NETD_PAGES")
            .and_then(|v| core::str::from_utf8(v).ok())
            .and_then(|v| v.parse::<u64>().ok())
        {
            limits[2] = n;
        }
        let j = sys::job_create(job, limits);
        if j.status != 0 {
            return 29;
        }
        j.a1 as u64
    };
    let (claim, dev, [q, rx, tx]) = match claim(devmgr_ch, drv_job) {
        Ok(x) => x,
        Err(e) => {
            let code = e.at_startup("the device claim", 15);
            rt::println!("##NETSUP no device (code {code})");
            return code;
        }
    };
    // the ring VMO: committed up front, so mapping it in another job is allowed (OD81)
    let ring = sys::vmo_create(2);
    if ring.status != 0 || sys::vmo_commit(ring.a1 as u64, 0, 2 * 4096).status != 0 {
        return 16;
    }
    let ring = ring.a1 as u64;
    let me = sys::process_self().a1 as u64;
    if sys::process_map(me, ring, RING_VA, 0, 2 * 4096, PF_RW).status != 0 {
        return 17;
    }
    // SAFETY: the ring VMO was mapped read-write at `RING_VA` above, and stays mapped while the process runs.
    let shm = unsafe { Shm::at(RING_VA as usize) };
    netring::Mem::store(&shm, ctl::MAGIC, ctl::MAGIC_VALUE);
    netring::Mem::store(&shm, ctl::VERSION, ctl::VERSION_VALUE);
    netring::Mem::store(&shm, ctl::SLOTS, netring::SLOTS as u32);
    netring::Mem::store(&shm, ctl::SLOT_SIZE, netring::SLOT_SIZE as u32);
    netring::Mem::store(&shm, ctl::HDR_LEN, netring::HDR_LEN as u32);
    netring::Mem::store(&shm, ctl::FRAME_MAX, netring::FRAME_MAX as u32);
    netring::Mem::store(&shm, ctl::STATE, state::NONE);
    let blob = sys::vmo_create(1);
    if blob.status != 0 || sys::vmo_commit(blob.a1 as u64, 0, 4096).status != 0 {
        return 28;
    }
    let claim_arg = match devmgr::encode_claim_arg(&claim) {
        Ok(a) => a,
        Err(devmgr::EncodeError::NoMemory) => Err(NoMemory).or_abort("the driver's argument"),
        Err(_) => return 21,
    };
    let held = Held {
        next_gen: core::cell::Cell::new(1),
        fault: env.var(b"FAULT").map(|v| {
            let mut e = FVec::try_from_slice(b"FAULT=").or_abort("the fault entry");
            e.try_extend_from_slice(v).or_abort("the fault entry");
            e
        }),
        secret: (!stackless).then(|| secret_env(env.handle(Role::ServiceRegistry))),
        claim_arg,
        blob: blob.a1 as u64,
        devmgr: devmgr_ch,
        drv_job,
        netd_job: Cell::new(netd_job),
        netd_limits,
        restarts_of_netd: Cell::new(false),
        parent_job: job,
        claim,
        dev: RefCell::new(dev),
        stats: Cell::new(ReclaimStats::default()),
        released: Cell::new(false),
        rx,
        tx,
        q,
        ring,
        shm,
    };
    if rig {
        let Some(parent) = parent else { return 3 };
        return rig_mode(&held, parent);
    }
    let Some(drv_image) = read_bin(bi, b"bin/netdrv") else {
        return 19;
    };
    // (two children: the driver and the stack)
    let mut sup = Supervisor::new(Policy::NET, 2).or_abort("the restart record");
    let mut drv = Child::new("netdrv");
    let (p, stack_end) = match spawn_driver(&held, drv_image) {
        Ok(x) => x,
        Err(e) => return e.at_startup("the first driver", 23),
    };
    drv.proc = Some(p);
    if stackless {
        // the self-tests are the stack: hand them its handles and let them drive
        let Some(parent) = parent else { return 3 };
        let mut hs = match stack_handles(&held, stack_end) {
            Ok(h) => h,
            Err(e) => return e.at_startup("the stack's handles", 24),
        };
        let (hs, n) = hs.give();
        let r = sys::channel_write(parent, b"netsup".as_ptr(), 6, hs.as_ptr(), n);
        if r.status != 0 {
            return 25;
        }
        // supervise nothing more: wait until the driver ends or the parent goes away
        loop {
            let w = sys::object_wait(p, signals::TERMINATED, sys::clock_get() + 200);
            if let Err(status) = woken(w.status) {
                sys::process_kill(p, -1);
                return wait_failed(status);
            }
            if w.status == 0 && w.a1 as u32 & signals::TERMINATED != 0 {
                let code = sys::process_exit_code(p).a1 as i32;
                rt::println!("##NETSUP child=netdrv exit={code}");
                return 0;
            }
            if sys::object_signals(parent).a1 as u32 & signals::PEER_CLOSED != 0 {
                sys::process_kill(p, -1);
                let _ = sys::object_wait(p, signals::TERMINATED, sys::clock_get() + 2000);
                return 0;
            }
        }
    }
    // ---- the full system: netd as well, and the supervision loop ----
    let (Some(registry), Some(ctl_parent)) = (env.handle(Role::ServiceRegistry), parent) else {
        return 3;
    };
    let Some(netd_image) = read_bin(bi, b"bin/netd") else {
        return 26;
    };
    let pair = sys::channel_create();
    if pair.status != 0 {
        return 27;
    }
    let (mut sup_end, netd_sup_end) = (pair.a1 as u64, pair.a2 as u64);
    let mut dhcpc = Child::new("dhcpc");
    let mut netd = Child::new("netd");
    match spawn_netd(&held, netd_image, stack_end, registry, netd_sup_end) {
        Ok(p) => netd.proc = Some(p),
        Err(e) => return e.at_startup("the first netd", 23),
    }
    let port = sys::port_create().a1 as u64;
    let _ = sys::port_bind(
        port,
        ctl_parent,
        signals::READABLE | signals::PEER_CLOSED,
        8,
    );
    // (the parent's end alone, under a key of its own: still watched once key 8 is unbound)
    if sys::port_bind(port, ctl_parent, signals::PEER_CLOSED, 9).status != 0 {
        return 20;
    }
    if bind(port, &mut drv, 0).is_err() || bind(port, &mut netd, 1).is_err() {
        return 20;
    }
    let dhcp_image = if want_dhcp {
        read_bin(bi, b"bin/dhcpc")
    } else {
        None
    };
    if let Some(img) = dhcp_image {
        if let Err(e) = start_dhcpc(&held, img, registry, port, &mut dhcpc) {
            rt::println!("##NETSUP dhcpc not started ({e:?})");
        }
    }
    rt::println!("##NETSUP up");
    let mut net = Network {
        held: &held,
        drv_image,
        netd_image,
        dhcp_image,
        registry,
        port,
    };
    // when each child's restart is due (room for the three there are)
    let mut pending: [Option<u64>; 3] = [None; 3];
    let mut down = false;
    let mut deaf = false;
    loop {
        if down {
            // nothing restarts any more: the function, its domain and the DMA memory go back (IOMMU-SPEC 10.2)
            release_device(&held);
        }
        let deadline = pending.iter().flatten().copied().min().unwrap_or(u64::MAX);
        let r = sys::port_wait(port, deadline);
        let woke = match woken(r.status) {
            Ok(w) => w,
            Err(status) => {
                // (nothing can be watched any more: the children do not run on unsupervised)
                for c in [&mut drv, &mut netd, &mut dhcpc] {
                    c.kill();
                }
                return wait_failed(status);
            }
        };
        let now2 = sys::clock_get();
        // restarts that are due
        let mut due = [false; 3];
        for (d, p) in due.iter_mut().zip(pending.iter_mut()) {
            if p.is_some_and(|t| t <= now2) {
                *p = None;
                *d = true;
            }
        }
        // (the stack first: its restart makes a new driver too, so a driver restart that is due with it is not made as well)
        for c in [1usize, 2, 0] {
            if !due[c] || down {
                continue;
            }
            let made = match c {
                1 => {
                    due[0] = false;
                    pending[0] = None;
                    net.restart_both(&mut drv, &mut netd, &mut dhcpc, &mut sup_end)
                }
                2 => match dhcp_image {
                    Some(img) => start_dhcpc(&held, img, registry, port, &mut dhcpc),
                    None => Ok(()),
                },
                _ if netd.proc.is_some() => net.restart_driver(&mut drv, sup_end),
                _ => Ok(()),
            };
            if let Err(e) = made {
                // (a refusal for memory is recorded on the child, which stays down; anything else takes the network down)
                if !e.is_refusal() {
                    down = true;
                    rt::println!("##NETSUP down reason=restart child={c} ({e:?})");
                }
            }
        }
        if woke == Woken::TimedOut {
            continue;
        }
        let key = r.a1 as u64;
        let (seq, which) = (key >> 4, key & 15);
        match which {
            1..=3 => {
                let idx = which - 1;
                let child = match idx {
                    0 => &mut drv,
                    1 => &mut netd,
                    _ => &mut dhcpc,
                };
                if child.seq != seq {
                    continue; // a killed predecessor's late event
                }
                let Some(p) = child.proc.take() else { continue };
                let code = sys::process_exit_code(p).a1 as i32;
                sys::handle_close(p);
                child.last_exit = code;
                child.restarts += 1;
                let name = child.name;
                let restarts = child.restarts;
                let gen = held.shm.load64(ctl::GENERATION);
                rt::println!("##NETSUP child={name} exit={code} restarts={restarts} gen={gen}");
                // the flight record (NET-SPEC 9.4, reduced): the shared counters at the moment a child died
                let c = |i: usize| held.shm.load64(ctl::STATS + 8 * i);
                rt::println!(
                    "##NETFR rx={} tx={} rx_ring_full={} rx_bad_header={} violations={} doorbells={}/{}",
                    c(netring::stat::RX_FRAMES),
                    c(netring::stat::TX_FRAMES),
                    c(netring::stat::RX_DROPPED_RING_FULL),
                    c(netring::stat::RX_BAD_HEADER),
                    c(netring::stat::RING_VIOLATIONS),
                    c(netring::stat::DOORBELLS_SENT),
                    c(netring::stat::DOORBELLS_SUPPRESSED)
                );
                if down {
                    continue;
                }
                // the driver is dead: quiet the device and destroy its domain now (IOMMU-SPEC 10.2), not at the next start, so no
                // DMA of the dead driver's outlives it through the backoff; the next driver starts on this fresh claim
                if idx == 0 {
                    if let Err(e) = reclaim(&held) {
                        rt::println!("##NETSUP re-claim failed ({e:?})");
                        if e.is_refusal() {
                            // (the manager released the old claim first: the device is quiet. The restart is not made.)
                            drv.refuse();
                            continue;
                        }
                        rt::println!("##NETSUP down reason=reclaim");
                        down = true;
                    }
                }
                // exits that are only the consequence of the stack's death (the driver sees its control channel close, the DHCP
                // client its connections) are restarted at once and do not count against the intensity limit
                let consequence = (idx == 0 && code == 31) || (idx == 2 && code == 8);
                if consequence {
                    pending[idx as usize] = Some(now2);
                    continue;
                }
                // (netd's exit 9: it could not read the machine or its job, so it has no budget; a restart would read the same)
                let no_budget = idx == 1 && code == 9;
                if no_budget {
                    rt::println!("##NETSUP netd has no memory budget (exit 9): not restarted");
                }
                let restartable = !(20..=24).contains(&code) && !no_budget;
                match sup.on_exit(idx as usize, now2 * supervise::MS, restartable) {
                    Action::Restart { delay } => {
                        pending[idx as usize] = Some(now2 + delay / supervise::MS)
                    }
                    Action::Down => {
                        down = true;
                        rt::println!("##NETSUP down reason={:?}", sup.down_reason());
                    }
                }
                if down {
                    // the network is marked down: nothing keeps restarting, and the stack's listeners close (the registry
                    // answers UNAVAILABLE from now on)
                    pending = [None; 3];
                    for c in [&mut drv, &mut netd, &mut dhcpc] {
                        c.kill();
                    }
                }
            }
            8 | 9 => {
                // the control channel: Status and Restart
                let mut b = [0u8; 32];
                loop {
                    let rd = sys::channel_read(
                        ctl_parent,
                        b.as_mut_ptr(),
                        b.len(),
                        core::ptr::null_mut(),
                        0,
                    );
                    if rd.status != 0 {
                        // (a message too big for any request stays queued: the channel is not watched again)
                        deaf |= rd.status == rt::abi::status::Status::BufferTooSmall.code();
                        break;
                    }
                    if rd.a1 < 8 {
                        continue;
                    }
                    let txid = [b[0], b[1], b[2], b[3]];
                    let op = u16::from_le_bytes([b[4], b[5]]);
                    let mut reply = Reply::new(txid);
                    match op {
                        1 => {
                            for c in [&drv, &netd, &dhcpc] {
                                reply.put(&[u8::from(c.proc.is_some())]);
                                reply.put(&c.restarts.to_le_bytes());
                                reply.put(&c.last_exit.to_le_bytes());
                            }
                            reply.put(&[u8::from(down)]);
                            reply.put(&held.shm.load64(ctl::GENERATION).to_le_bytes());
                            // the device side (IOMMU11): re-claims, the driver job's I/O-mapped pages just after the last one and now,
                            // its vectors now, and the device work only the safety poll found
                            let st = held.stats.get();
                            reply.put(&st.reclaims.to_le_bytes());
                            reply.put(&st.io_pages_after.to_le_bytes());
                            for which in [sys::Reading::IoPages, sys::Reading::IoVectors] {
                                reply.put(
                                    &(sys::job_usage(held.drv_job, which).a1 as u64).to_le_bytes(),
                                );
                            }
                            reply.put(
                                &held
                                    .shm
                                    .load64(ctl::STATS + 8 * netring::stat::POLL_FOUND)
                                    .to_le_bytes(),
                            );
                            // the driver runs in the job the claim limits and charges (IOMMU-SPEC 9 step 2): its processes, and the
                            // limits the manager set on I/O-mapped pages and vectors
                            let info = |which| sys::job_usage(held.drv_job, which);
                            for v in [
                                info(sys::Reading::Processes).a1,
                                info(sys::Reading::IoPages).a2,
                                info(sys::Reading::IoVectors).a2,
                            ] {
                                reply.put(&(v as u64).to_le_bytes());
                            }
                            // (FA9) per child: down because a restart was refused for memory
                            for c in [&drv, &netd, &dhcpc] {
                                reply.put(&[u8::from(c.refused)]);
                            }
                        }
                        2 => {
                            let which = if rd.a1 >= 9 { b[8] } else { 255 };
                            let child = match which {
                                0 => &drv,
                                1 => &netd,
                                _ => &dhcpc,
                            };
                            match child.proc {
                                Some(p) => {
                                    sys::process_kill(p, -3000);
                                }
                                // a child whose restart was refused for memory: this asks for it again
                                None if child.refused && !down => {
                                    // (a restart that is still due for what this one starts is made by this one)
                                    if which == 1 || (which == 0 && netd.proc.is_none()) {
                                        pending[0] = None;
                                        pending[1] = None;
                                    } else {
                                        pending[usize::from(which.min(2))] = None;
                                    }
                                    let made = match which {
                                        0 if netd.proc.is_some() => {
                                            net.restart_driver(&mut drv, sup_end)
                                        }
                                        0 | 1 => net.restart_both(
                                            &mut drv,
                                            &mut netd,
                                            &mut dhcpc,
                                            &mut sup_end,
                                        ),
                                        _ => match dhcp_image {
                                            Some(img) => {
                                                start_dhcpc(&held, img, registry, port, &mut dhcpc)
                                            }
                                            None => Ok(()),
                                        },
                                    };
                                    match made {
                                        Ok(()) => {}
                                        Err(e) if e.is_refusal() => {
                                            reply.status(rt::abi::status::Status::NoMemory.code())
                                        }
                                        Err(e) => {
                                            down = true;
                                            rt::println!("##NETSUP down reason=restart ({e:?})");
                                            reply.status(-10);
                                        }
                                    }
                                }
                                None => reply.status(-10),
                            }
                        }
                        _ => reply.status(-4),
                    }
                    // (by the call's reply id when the client is in a `channel_call`, plainly when it writes and reads)
                    let _ = rt::service::answer(ctl_parent, rd.a3 as u64, reply.bytes(), &[]);
                }
                if sys::object_signals(ctl_parent).a1 as u32 & signals::PEER_CLOSED != 0 {
                    // whoever started us is gone: end the stack and leave
                    for c in [&mut drv, &mut netd, &mut dhcpc] {
                        c.kill();
                    }
                    return 0;
                }
                // (a level binding left with its message unread would be reported for ever)
                if deaf {
                    let _ = sys::port_unbind(port, 8);
                } else {
                    let _ = sys::port_rearm(port, 8);
                }
            }
            _ => {}
        }
    }
}

/// The control channel's reply: `txid`, a status, and for `Status` the record; in the loop's frame.
struct Reply {
    b: [u8; 112],
    n: usize,
}

impl Reply {
    fn new(txid: [u8; 4]) -> Reply {
        let mut b = [0; 112];
        b[..4].copy_from_slice(&txid);
        Reply { b, n: 8 }
    }

    fn status(&mut self, s: i32) {
        self.b[4..8].copy_from_slice(&s.to_le_bytes());
    }

    fn put(&mut self, v: &[u8]) {
        // INVARIANT: the status record is 107 bytes
        if let Some(to) = self.b.get_mut(self.n..self.n + v.len()) {
            to.copy_from_slice(v);
            self.n += v.len();
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
}

/// Watch `c`'s process for its end: the key is `(incarnation << 4) | child index + 1` (children: 0 driver, 1 stack, 2 dhcpc). A refused watch
/// ends the child (it would be unsupervised).
fn bind(port: u64, c: &mut Child, idx: u64) -> Result<(), Fail> {
    c.seq += 1;
    let Some(p) = c.proc else {
        return Ok(());
    };
    let r = sys::port_bind_flags(
        port,
        p,
        signals::TERMINATED,
        c.seq << 4 | (idx + 1),
        rt::abi::port_flags::ONESHOT,
    );
    if r.status != 0 {
        c.kill();
        return Err(refused(r.status, 20));
    }
    Ok(())
}

fn start_dhcpc(
    held: &Held,
    image: rt::spawn::ImageRef,
    registry: u64,
    port: u64,
    dhcpc: &mut Child,
) -> Result<(), Fail> {
    let r = spawn_dhcpc(held, image, registry).and_then(|p| {
        dhcpc.proc = Some(p);
        bind(port, dhcpc, 2)
    });
    match r {
        Ok(()) => dhcpc.refused = false,
        Err(e) if e.is_refusal() => dhcpc.refuse(),
        Err(_) => {}
    }
    r
}

/// What a restart starts from.
struct Network<'a> {
    held: &'a Held,
    drv_image: rt::spawn::ImageRef,
    netd_image: rt::spawn::ImageRef,
    dhcp_image: Option<rt::spawn::ImageRef>,
    registry: u64,
    port: u64,
}

impl Network<'_> {
    /// A new driver for the running stack, which is sent the new control channel's end.
    fn restart_driver(&mut self, drv: &mut Child, sup_end: u64) -> Result<(), Fail> {
        let r = spawn_driver(self.held, self.drv_image).and_then(|(p, ctl_end)| {
            drv.proc = Some(p);
            let mut end = Handles::new();
            end.push(ctl_end);
            bind(self.port, drv, 0)?;
            let (hs, n) = end.give();
            let w = sys::channel_write(sup_end, b"ctl".as_ptr(), 3, hs.as_ptr(), n);
            if w.status != 0 {
                sys::handle_close(ctl_end);
                // (a stack that has ended: its exit is on the way, and restarts both)
                if w.status != rt::abi::status::Status::PeerClosed.code() {
                    drv.kill();
                    return Err(refused(w.status, 25));
                }
            }
            Ok(())
        });
        match r {
            Ok(()) => drv.refused = false,
            Err(e) if e.is_refusal() => drv.refuse(),
            Err(_) => {}
        }
        r
    }

    /// After the stack died: a new driver and a new stack together (a new control channel, generation + 1); `sup_end` becomes our end of the new
    /// supervisor channel. A refusal for memory leaves both down, recorded.
    fn restart_both(
        &mut self,
        drv: &mut Child,
        netd: &mut Child,
        dhcpc: &mut Child,
        sup_end: &mut u64,
    ) -> Result<(), Fail> {
        netd.kill();
        drv.kill();
        let r = (|| {
            let (dp, ctl_end) = spawn_driver(self.held, self.drv_image)?;
            drv.proc = Some(dp);
            let mut end = Handles::new();
            end.push(ctl_end);
            bind(self.port, drv, 0)?;
            // (a fresh supervisor channel for the new stack; the old one died with it)
            let pair = sys::channel_create();
            if pair.status != 0 {
                return Err(refused(pair.status, 20));
            }
            let mut ours = Handles::new();
            ours.push(pair.a1 as u64);
            end.give();
            netd.proc = Some(spawn_netd(
                self.held,
                self.netd_image,
                ctl_end,
                self.registry,
                pair.a2 as u64,
            )?);
            bind(self.port, netd, 1)?;
            ours.give();
            sys::handle_close(core::mem::replace(sup_end, pair.a1 as u64));
            Ok(())
        })();
        match r {
            Ok(()) => {
                drv.refused = false;
                netd.refused = false;
                // (a DHCP client whose own restart was refused goes with the new stack)
                if let (true, Some(img)) = (dhcpc.refused, self.dhcp_image) {
                    let _ = start_dhcpc(self.held, img, self.registry, self.port, dhcpc);
                }
            }
            Err(e) if e.is_refusal() => {
                drv.kill();
                drv.refuse();
                netd.refuse();
            }
            Err(_) => {}
        }
        r
    }
}

/// Start the stack. `ctl_end` and `sup_end` are taken, whatever happens.
fn spawn_netd(
    h: &Held,
    image: rt::spawn::ImageRef,
    ctl_end: u64,
    registry: u64,
    sup_end: u64,
) -> Result<u64, Fail> {
    let mut theirs = Handles::new();
    theirs.push(sup_end);
    let mut ctl = Handles::new();
    ctl.push(ctl_end);
    // a job of its own for each start (the first was made with the supervisor; a restart replaces the dead stack's)
    if h.netd_job.get() != 0 && h.restarts_of_netd.get() {
        let j = sys::job_create(h.parent_job, &h.netd_limits);
        if j.status != 0 {
            return Err(refused(j.status, 29));
        }
        sys::handle_close(h.netd_job.replace(j.a1 as u64));
    }
    h.restarts_of_netd.set(true);
    ctl.give();
    let mut hs = stack_handles(h, ctl_end)?;
    // a connection of its own to the registry (a duplicate of the handle would share one channel with us)
    let reg = rt::fs::Fs::new(registry)
        .clone_conn(proto::file::rights::ALL)
        .map_err(|e| refused(e.status(), 25))?;
    hs.push(reg.ch);
    theirs.give();
    hs.push(sup_end);
    hs.push(dup(h.blob, Rights::SAME, 25)?);
    // the job it runs in, INSPECT (and TRANSFER, to give it to the child) only: for reading its limits
    hs.push(dup(
        h.netd_job.get(),
        Rights::INSPECT.union(Rights::TRANSFER),
        25,
    )?);
    let roles = [
        (Role::NetRing, 0),
        (Role::NetRxPool, 1),
        (Role::NetTxPool, 2),
        (Role::NetCtl, 3),
        (Role::ServiceRegistry, 4),
        (Role::ServiceInit, 5),
        (Role::NetConfigBlob, 6),
        (Role::OwnJob, 7),
    ];
    let mut s = Startup::of(&[b"netd"], &roles)?;
    if let Some(e) = &h.fault {
        s.push_env(e)?;
    }
    if let Some(secret) = &h.secret {
        s.push_env(&secret.entry)?;
        s.push_env(secret.source)?;
    }
    let bytes = encode(&s)?;
    // in the stack's own job, so that what it may use is what that job has
    let (hs, n) = hs.give();
    image
        .spawn_in(&bytes, &hs[..n], h.netd_job.get())
        .map_err(|e| {
            rt::println!("##NETSUP cannot start netd: {e:?}");
            refusal::spawn_failed(e, 23)
        })
}

/// `netd`'s two environment entries about its secret.
struct Secret {
    /// `SECRET=<32 hex>`.
    entry: [u8; 39],
    source: &'static [u8],
}

/// The TCP secret for `netd` (S9-SPEC 5.10), derived with HKDF-SHA256 from 32 bytes of the system's generator
/// (`/svc/random`, seeded by the entropy device). Without it (no entropy device, or `rngd` not running) a stand-in is used
/// and said so in the entry `SECRET_SRC=standin`: a hash of the clock, which an observer of the boot could guess
/// (work item T99); the debt is loud on purpose. The stack keeps the secret across its own restarts because `netsup` holds it.
fn secret_env(registry: Option<u64>) -> Secret {
    let mut seed = [0u8; 32];
    let mut from_rngd = false;
    if let Some(reg) = registry {
        let mut fs = rt::fs::Fs::new(reg);
        // (the open waits in the registry for `rngd`; this deadline, on the first call, is netsup's own: the stack is not held up for ever by a
        // generator that never comes, and the stand-in below says so)
        if let Ok(mut r) = rt::random::Random::connect(&mut fs) {
            from_rngd = r.fill(&mut seed, sys::clock_get() + 15_000).is_ok();
        }
    }
    if !from_rngd {
        let t = sys::clock_get().to_le_bytes();
        let mut text = [0u8; 23];
        text[..15].copy_from_slice(b"netsup stand-in");
        text[15..].copy_from_slice(&t);
        seed = rngcore::sha256(&text);
    }
    let mut key = [0u8; 16];
    let _ = rngcore::hkdf(b"riscv-os netd v1", &seed, b"tcp isn and ports", &mut key);
    rngcore::drbg::wipe(&mut seed);
    let mut entry = [0u8; 39];
    entry[..7].copy_from_slice(b"SECRET=");
    for (i, b) in key.into_iter().enumerate() {
        entry[7 + 2 * i] = b"0123456789abcdef"[usize::from(b >> 4)];
        entry[8 + 2 * i] = b"0123456789abcdef"[usize::from(b & 15)];
    }
    rt::println!(
        "##NETSUP tcp secret from {}",
        if from_rngd {
            "rngd"
        } else {
            "stand-in (no entropy source)"
        }
    );
    Secret {
        entry,
        source: if from_rngd {
            b"SECRET_SRC=rngd"
        } else {
            b"SECRET_SRC=standin"
        },
    }
}

/// Start the DHCP client with a view of `/svc` holding only the two names it needs.
fn spawn_dhcpc(h: &Held, image: rt::spawn::ImageRef, registry: u64) -> Result<u64, Fail> {
    let mut reg = rt::fs::Fs::new(registry);
    let view = reg
        .view(&[b"net-priv", b"net-config"], proto::file::rights::READ)
        .map_err(|e| refused(e.status(), 25))?;
    let mut hs = Handles::new();
    hs.push(view.ch);
    hs.push(dup(h.blob, Rights::SAME, 25)?);
    let s = Startup::with(
        &[b"dhcpc"],
        &[],
        &[(b"/svc", 0)],
        &[(Role::NetConfigBlob, 1)],
    )?;
    let bytes = encode(&s)?;
    let (hs, n) = hs.give();
    image.spawn(&bytes, &hs[..n]).map_err(|e| {
        rt::println!("##NETSUP cannot start dhcpc: {e:?}");
        refusal::spawn_failed(e, 23)
    })
}

/// `stackless rig` (see the header comment): the device-side handles a driver gets, and the stack's two pool views, to `parent` in
/// one message (the claim's encoding, then `DRIVER_ROLES`' handles, then the receive and the transmit pool as `netd` gets them);
/// then each fault the device takes, read with the domain's control handle, as a message `fault | word u64 | io_address u64`, until
/// `parent` goes away.
fn rig_mode(h: &Held, parent: u64) -> i32 {
    let Ok(mut hs) = driver_handles(h) else {
        return 24;
    };
    let ro = Rights::READ
        .union(VmoRights::MAP.rights())
        .union(Rights::TRANSFER)
        .union(Rights::INSPECT);
    let (Ok(srx), Ok(stx)) = (dup(h.rx, ro, 24), dup(h.tx, ro.union(Rights::WRITE), 24)) else {
        return 24;
    };
    hs.push(srx);
    hs.push(stx);
    let msg = match devmgr::encode_claim_pci_reply(0, &h.claim) {
        Ok(m) => m,
        Err(devmgr::EncodeError::NoMemory) => Err(NoMemory).or_abort("the rig's claim"),
        Err(_) => return 24,
    };
    let (hs, n) = hs.give();
    if sys::channel_write(parent, msg.as_ptr(), msg.len(), hs.as_ptr(), n).status != 0 {
        return 25;
    }
    let domain = h.dev.borrow().domain;
    loop {
        let w = sys::object_wait(domain, signals::DEVICE_FAULT, sys::clock_get() + 100);
        let woke = match woken(w.status) {
            Ok(woke) => woke,
            Err(status) => return wait_failed(status),
        };
        if woke == Woken::Ready {
            loop {
                let r = sys::iodomain_fault_read(domain);
                if r.status != 0 {
                    break;
                }
                let mut m = [0u8; 21];
                m[..5].copy_from_slice(b"fault");
                m[5..13].copy_from_slice(&(r.a1 as u64).to_le_bytes());
                m[13..].copy_from_slice(&(r.a2 as u64).to_le_bytes());
                let _ = sys::channel_write(parent, m.as_ptr(), m.len(), core::ptr::null(), 0);
            }
        }
        if sys::object_signals(parent).a1 as u32 & signals::PEER_CLOSED != 0 {
            return 0;
        }
    }
}
