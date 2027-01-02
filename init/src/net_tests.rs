//! The network tests of the boot suite (S8, NET-SPEC 12.2): included by `suite.rs` as a child module so it can use the
//! suite's helpers. Each test starts what it needs (device manager, `netsup` and its children) in jobs of its own and
//! ends with nothing left behind; a machine without a network device skips them (said plainly).
use super::*;
use netring::{ctl, msg, stat, state, Entry, Pool, Ring, RingId, Slot};

// (FA2: the daemons own this file; the suite includes it from there)
#[path = "../../daemons/src/netshm.rs"]
mod netshm;
use netshm::Shm;

// (28 GiB into the suite's fixed window, above the thread stacks: nothing the kernel places lands there, T272)
const RING_VA: u64 = FIXED_RINGS;
const RX_VA: u64 = RING_VA + 0x10_0000;
const TX_VA: u64 = RING_VA + 0x20_0000;
const OUR_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// The stack side of a running driver, as the tests play it.
struct Net {
    shm: Shm,
    ring: u64,
    rx: u64,
    tx: u64,
    /// The driver's control channel: its user bit 0 is the doorbell both ways.
    ctl: u64,
    /// `netsup`, the device manager and the channel that keeps the manager's connection.
    sup: u64,
    mgr: u64,
    mgr_chan: u64,
    jobs: [u64; 2],
}

fn spawn_prog(
    bi: u64,
    name: &[u8],
    args: &[&[u8]],
    roles: Vec<(Role, u32)>,
    handles: &[u64],
    job: u64,
) -> Result<u64, Detail> {
    spawn_prog_env(bi, name, args, roles, Vec::new(), handles, job)
}

fn spawn_prog_env(
    bi: u64,
    name: &[u8],
    args: &[&[u8]],
    roles: Vec<(Role, u32)>,
    env: Vec<Vec<u8>>,
    handles: &[u64],
    job: u64,
) -> Result<u64, Detail> {
    let (off, len) = image_entry(bi, name)?;
    let image = rt::spawn::ImageRef {
        vmo: bi,
        offset: off,
        len,
    };
    let s = crate::startup_of_vecs(
        args.iter().map(|a| a.to_vec()).collect(),
        env,
        vec![],
        roles,
    );
    let bytes = s.encode_inline().map_err(|_| msg_at(line!()))?;
    image.spawn_in(&bytes, handles, job).map_err(|e| {
        let mut d = Detail::new();
        let _ = core::fmt::Write::write_fmt(&mut d, format_args!("spawn: {e:?}"));
        d
    })
}

/// `rngd`'s own job, made for it alone under `parent` (IOMMU-SPEC 9 step 2: the claim names the job the driver runs in, which pays
/// and carries the manager's finite limits), and `rngd`'s connection to the manager **bound to it** (`Connect` with the job, made
/// on our connection `mine`): (the job, rngd's end). `rngd` gets only the connection, never a handle to a job.
fn rngd_job_and_conn(parent: u64, mine: u64, txid: u32) -> Result<(u64, u64), Detail> {
    let j = job(parent, u64::MAX, u64::MAX, u64::MAX)?;
    let r = (|| {
        let for_mgr = ok(
            sys::handle_duplicate(
                j,
                Rights::MANAGE
                    .union(abi::rights::JobRights::SET_LIMITS.rights())
                    .union(Rights::INSPECT)
                    .union(Rights::DUPLICATE)
                    .union(Rights::TRANSFER)
                    .0,
            ),
            "the entropy driver's job for the manager",
        )?
        .a1 as u64;
        let (ours, theirs) = channel()?;
        let status = connect_with(mine, txid, &[theirs, for_mgr])?;
        if status != proto::devmgr::Status::Ok {
            sys::handle_close(ours);
        }
        ensure_eq!(
            status,
            proto::devmgr::Status::Ok,
            "connect a client bound to the entropy driver's job"
        );
        Ok(ours)
    })();
    match r {
        Ok(c) => Ok((j, c)),
        Err(e) => {
            sys::handle_close(j);
            Err(e)
        }
    }
}

/// `Connect` on `mine` with `hs` (the new client's end, and a job to bind it to if any): the manager's answer.
fn connect_with(mine: u64, txid: u32, hs: &[u64]) -> Result<proto::devmgr::Status, Detail> {
    let req = proto::devmgr::encode_connect(txid).unwrap();
    ensure_eq!(
        st(sys::channel_write(
            mine,
            req.as_ptr(),
            req.len(),
            hs.as_ptr(),
            hs.len()
        )),
        Some(S::Ok),
        "send Connect"
    );
    devmgr_status(mine, txid)
}

/// The manager's `txid | status` answer on `ch`.
fn devmgr_status(ch: u64, txid: u32) -> Result<proto::devmgr::Status, Detail> {
    ensure_eq!(
        st(sys::object_wait(ch, sig::READABLE, sys::clock_get() + 5000)),
        Some(S::Ok),
        "the manager answers"
    );
    let mut rb = [0u8; 16];
    let r = sys::channel_read(ch, rb.as_mut_ptr(), 16, core::ptr::null_mut(), 0);
    ensure_eq!(st(r), Some(S::Ok), "read the answer");
    let (t, status) = proto::devmgr::decode_reply(&rb[..r.a1]).ok_or_else(|| msg_at(line!()))?;
    ensure_eq!(t, txid, "the answer's txid");
    Ok(status)
}

/// The job a device's supervisor (`netsup`) makes the driver's job under (IOMMU11: that job pays for the
/// device's domain and its DMA VMOs): a duplicate of `j` that can make children and be inspected, nothing more.
fn parent_job(j: u64) -> Result<u64, Detail> {
    Ok(ok(
        sys::handle_duplicate(
            j,
            Rights::MANAGE
                .union(Rights::INSPECT)
                .union(Rights::DUPLICATE)
                .union(Rights::TRANSFER)
                .0,
        ),
        "a job to make the device's job under",
    )?
    .a1 as u64)
}

/// Start the device manager in job `mj`: (its process, our connection, a second connection for `netsup`: a claim lives as long as its
/// connection).
fn start_mgr(res: u64, bi: u64, mj: u64) -> Result<(u64, u64, u64), Detail> {
    // the device manager, and a second connection for `netsup` (a claim lives as long as its connection)
    let (mine, theirs) = channel()?;
    let res_dup = ok(sys::handle_duplicate(res, Rights::SAME.0), "dup resource")?.a1 as u64;
    let bi_dup = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup image")?.a1 as u64;
    let mgr = spawn_prog(
        bi,
        b"bin/devmgr",
        &[b"devmgr"],
        vec![
            (Role::Resource, 0),
            (Role::BootImage, 1),
            (Role::Job, 2),
            (Role::ServiceDevmgr, 3),
        ],
        &[
            res_dup,
            bi_dup,
            ok(
                sys::handle_duplicate(mj, Rights::SAME.0),
                "dup the manager's job",
            )?
            .a1 as u64,
            theirs,
        ],
        mj,
    )?;
    let (sup_end, mgr_end) = channel()?;
    let req = proto::devmgr::encode_connect(1).unwrap();
    ensure_eq!(
        st(sys::channel_write(
            mine,
            req.as_ptr(),
            req.len(),
            &mgr_end,
            1
        )),
        Some(S::Ok),
        "connect a second client"
    );
    let w = sys::object_wait(mine, sig::READABLE, sys::clock_get() + 5000);
    ensure_eq!(st(w), Some(S::Ok), "the manager answers the connect");
    let mut rb = [0u8; 16];
    sys::channel_read(mine, rb.as_mut_ptr(), 16, core::ptr::null_mut(), 0);
    Ok((mgr, mine, sup_end))
}

/// Start the device manager and `netsup` (stackless: the test is the stack). `Ok(None)`: no network device on this machine.
fn start_stack() -> Result<Option<Net>, Detail> {
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let bi = boot_image_vmo()?;
    let root = root_job()?;
    let mj = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    let sj = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    sys::handle_close(root);
    let (mgr, mine, sup_end) = start_mgr(res, bi, mj)?;
    let (parent, parent_theirs) = channel()?;
    let bi2 = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup image")?.a1 as u64;
    let sup = spawn_prog(
        bi,
        b"bin/netsup",
        &[b"netsup", b"stackless"],
        vec![
            (Role::ServiceDevmgr, 0),
            (Role::BootImage, 1),
            (Role::ServiceInit, 2),
            (Role::Job, 3),
        ],
        &[sup_end, bi2, parent_theirs, parent_job(sj)?],
        sj,
    )?;
    // the stack's handles arrive in one message
    let w = sys::object_wait(
        parent,
        sig::READABLE | sig::PEER_CLOSED,
        sys::clock_get() + 5000,
    );
    ensure_eq!(st(w), Some(S::Ok), "netsup answers");
    let mut b = [0u8; 16];
    let mut hs = [0u64; 8];
    let r = sys::channel_read(parent, b.as_mut_ptr(), 16, hs.as_mut_ptr(), 8);
    if r.status != 0 {
        // netsup ended without handing anything over: no device (exit code 13)
        wait_ended(sup, 3000)?;
        let code = sys::process_exit_code(sup).a1 as i64;
        for h in [sup, mgr, mine, parent, mj, sj] {
            sys::handle_close(h);
        }
        ensure_eq!(
            code,
            13,
            "netsup's exit code without a network device (NoDevice)"
        );
        return Ok(None);
    }
    ensure_eq!(
        (r.a1, r.a2),
        (6, 4),
        "netsup hands over six bytes and four handles"
    );
    let me = me()?;
    let ring = hs[0];
    ok(
        sys::process_map(me, ring, RING_VA, 0, 2 * 4096, PF_R | PF_W),
        "map the rings",
    )?;
    ok(
        sys::process_map(me, hs[1], RX_VA, 0, 64 * 4096, PF_R),
        "map the receive pool read-only",
    )?;
    ok(
        sys::process_map(me, hs[2], TX_VA, 0, 64 * 4096, PF_R | PF_W),
        "map the transmit pool",
    )?;
    sys::handle_close(parent);
    Ok(Some(Net {
        // SAFETY: the ring VMO was mapped read-write at `RING_VA` above, and stays mapped while the process runs.
        shm: unsafe { Shm::at(RING_VA as usize) },
        ring,
        rx: hs[1],
        tx: hs[2],
        ctl: hs[3],
        sup,
        mgr,
        mgr_chan: mine,
        jobs: [mj, sj],
    }))
}

impl Net {
    fn word(&self, off: usize) -> u32 {
        netring::Mem::load(&self.shm, off)
    }

    fn wait_state(&self, want: u32, ticks: u64) -> bool {
        let until = sys::clock_get() + ticks;
        while sys::clock_get() < until {
            if self.word(ctl::STATE) == want {
                return true;
            }
            sys::thread_yield();
        }
        self.word(ctl::STATE) == want
    }

    fn stat(&self, which: usize) -> u64 {
        self.shm.load64(ctl::STATS + 8 * which)
    }

    fn close(self) {
        let me = me().unwrap_or(0);
        for va in [RING_VA, RX_VA, TX_VA] {
            sys::process_unmap(me, va);
        }
        sys::process_kill(self.sup, -1);
        let _ = sys::object_wait(self.sup, sig::TERMINATED, sys::clock_get() + 3000);
        sys::process_kill(self.mgr, -1);
        let _ = sys::object_wait(self.mgr, sig::TERMINATED, sys::clock_get() + 3000);
        for h in [
            self.ring,
            self.rx,
            self.tx,
            self.ctl,
            self.sup,
            self.mgr,
            self.mgr_chan,
        ] {
            sys::handle_close(h);
        }
        // everything the two jobs held is gone
        let _ = job_settled_within(self.jobs[0], R::Pages, 0, 1000);
        let _ = job_settled_within(self.jobs[1], R::Pages, 0, 1000);
        sys::handle_close(self.jobs[0]);
        sys::handle_close(self.jobs[1]);
    }
}

fn arp_request_frame(target: [u8; 4]) -> Vec<u8> {
    let mut f = vec![0u8; 60];
    netwire::eth::write_header(
        &mut f,
        netwire::BROADCAST_MAC,
        OUR_MAC,
        netwire::eth::ETHERTYPE_ARP,
    )
    .unwrap();
    netwire::arp::write(
        &mut f[14..],
        &netwire::arp::Arp {
            op: 1,
            sha: OUR_MAC,
            spa: [10, 0, 2, 15],
            tha: [0; 6],
            tpa: target,
        },
    )
    .unwrap();
    f
}

fn read_ctl(ch: u64) -> Option<(u32, msg::Msg)> {
    let w = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 5000);
    if w.status != 0 {
        return None;
    }
    let mut b = [0u8; 64];
    let r = sys::channel_read(ch, b.as_mut_ptr(), 64, core::ptr::null_mut(), 0);
    if r.status != 0 {
        return None;
    }
    msg::decode(&b[..r.a1])
}

/// Q1 and the loopback of step 3: the driver attaches, and a real frame goes out through the rings and the real device
/// and its answer comes back (slirp answers an ARP request for its gateway).
pub fn net_driver_attaches_and_exchanges_a_frame() -> Outcome {
    let Some(n) = start_stack()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        ensure_eq!(
            n.word(ctl::MAGIC),
            ctl::MAGIC_VALUE,
            "the control header's magic"
        );
        ensure_eq!(
            (n.word(ctl::SLOTS), n.word(ctl::SLOT_SIZE)),
            (128, 2048),
            "slots and slot size"
        );
        // the driver says READY with its generation and the MAC the harness gave the device
        let Some((
            _,
            msg::Msg::Ready {
                generation,
                mac,
                link,
            },
        )) = read_ctl(n.ctl)
        else {
            return Err(msg_at(line!()));
        };
        ensure_eq!(generation, 1, "the first generation");
        ensure_eq!(mac, OUR_MAC, "the MAC is the one QEMU was given");
        ensure!(link, "link up");
        ensure_eq!(
            n.shm.load64(ctl::GENERATION),
            1,
            "the header carries the generation"
        );
        ensure!(
            n.wait_state(state::DRIVER_READY, 1000),
            "state DRIVER_READY"
        );
        let at = msg::encode_attach(2, generation);
        ensure_eq!(
            st(sys::channel_write(
                n.ctl,
                at.as_ptr(),
                at.len(),
                core::ptr::null(),
                0
            )),
            Some(S::Ok),
            "ATTACH"
        );
        ensure!(
            n.wait_state(state::STACK_ATTACHED, 1000),
            "state STACK_ATTACHED"
        );
        // send an ARP request for the gateway through a transmit slot
        let frame = arp_request_frame([10, 0, 2, 2]);
        let slot = 5u32;
        let base = TX_VA as usize + slot as usize * 2048;
        for i in 0..12 {
            // SAFETY: TX_VA maps the transmit pool read-write; slot 5's 2048 bytes are inside it.
            unsafe { core::ptr::write_volatile((base + i) as *mut u8, 0) };
        }
        for (i, b) in frame.iter().enumerate() {
            // SAFETY: as above.
            unsafe { core::ptr::write_volatile((base + 12 + i) as *mut u8, *b) };
        }
        let ready = Ring::new(&n.shm, RingId::TxReady);
        ensure!(
            ready
                .push(Entry {
                    slot,
                    len: frame.len() as u16
                })
                .is_ok(),
            "publish the frame"
        );
        sys::object_signal_peer(n.ctl, 0, 1 << 24);
        // the answer: wait for an rx_used entry holding an ARP reply from the gateway
        let until = sys::clock_get() + 3000;
        let mut got: Option<Vec<u8>> = None;
        let mut done = false;
        let rx_used = Ring::new(&n.shm, RingId::RxUsed);
        let tx_done = Ring::new(&n.shm, RingId::TxDone);
        let rx_free = Ring::new(&n.shm, RingId::RxFree);
        let mut stack_rx = Pool::rx_posted();
        while sys::clock_get() < until && !(got.is_some() && done) {
            if let Ok(Some(e)) = tx_done.pop() {
                ensure_eq!(e.slot, slot, "the transmit completion names our slot");
                done = true;
            }
            if let Ok(Some(e)) = rx_used.pop() {
                let e = netring::validate(RingId::RxUsed, e).map_err(|_| msg_at(line!()))?;
                stack_rx
                    .mv(e.slot, Slot::DeviceHas, Slot::StackHas)
                    .map_err(|_| msg_at(line!()))?;
                let mut f = vec![0u8; usize::from(e.len)];
                for (i, b) in f.iter_mut().enumerate() {
                    // SAFETY: RX_VA maps the receive pool read-only; the entry was validated (slot < 128, len <= 1514).
                    *b = unsafe {
                        core::ptr::read_volatile(
                            (RX_VA as usize + e.slot as usize * 2048 + 12 + i) as *const u8,
                        )
                    };
                }
                // the header the device wrote: no flags, no GSO
                // SAFETY: as above (first 12 bytes of the slot).
                let h0 = unsafe {
                    core::ptr::read_volatile((RX_VA as usize + e.slot as usize * 2048) as *const u8)
                };
                let h1 = unsafe {
                    core::ptr::read_volatile(
                        (RX_VA as usize + e.slot as usize * 2048 + 1) as *const u8,
                    )
                };
                ensure_eq!((h0, h1), (0, 0), "the receive header: no flags, gso none");
                let is_reply = f.len() >= 42 && f[12..14] == [8, 6] && f[20..22] == [0, 2];
                if is_reply {
                    got = Some(f);
                }
                rx_free
                    .push(Entry {
                        slot: e.slot,
                        len: 0,
                    })
                    .map_err(|_| msg_at(line!()))?;
                stack_rx
                    .mv(e.slot, Slot::StackHas, Slot::DeviceHas)
                    .map_err(|_| msg_at(line!()))?;
                sys::object_signal_peer(n.ctl, 0, 1 << 24);
            } else {
                sys::thread_yield();
            }
        }
        ensure!(done, "the driver reported the transmit done");
        let f = got.ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(f.len(), 64, "slirp's ARP reply is a 64-byte frame (observed in the capture); the ring length is the frame's, without the virtio header");
        let a = netwire::arp::parse(&f[14..]).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            (a.op, a.spa, a.tpa),
            (2, [10, 0, 2, 2], [10, 0, 2, 15]),
            "slirp answers for its gateway"
        );
        ensure_eq!(a.sha, [0x52, 0x55, 10, 0, 2, 2], "with the gateway's MAC");
        ensure!(
            n.stat(stat::TX_FRAMES) >= 1 && n.stat(stat::RX_FRAMES) >= 1,
            "the counters moved"
        );
        ensure_eq!(n.stat(stat::RING_VIOLATIONS), 0, "no ring violations");
        // the receive pool is read-only here: no write handle exists in this view (Q16)
        let w = sys::process_map(me()?, n.rx, RING_VA + 0x30_0000, 0, 4096, PF_R | PF_W);
        ensure_eq!(
            st(w),
            Some(S::AccessDenied),
            "the receive pool cannot be mapped writable from the stack's handle"
        );
        // every completion came by its vector: none was found only by the driver's safety poll
        ensure_eq!(
            n.stat(stat::POLL_FOUND),
            0,
            "device work found only by the safety poll"
        );
        Ok(())
    })();
    n.close();
    r
}

// ---- the full stack: netsup supervising netd and netdrv, the registry, clients over /svc ----

/// A running full stack as the tests see it.
struct Full {
    mgr: u64,
    mgr_chan: u64,
    sup: u64,
    /// The channel to `netsup` (Status, Restart).
    ctl: u64,
    reg: u64,
    /// The random service (`rngd`).
    rng: u64,
    /// The registry's root connection (it can publish, view).
    root: Fs,
    jobs: [u64; 3],
}

fn start_full() -> Result<Option<Full>, Detail> {
    start_full_with(false)
}

/// `dhcp`: let `netsup` start the DHCP client too (the static-configuration tests leave it out).
fn start_full_with(dhcp: bool) -> Result<Option<Full>, Detail> {
    start_full_opts(dhcp, None)
}

/// `fault`: a deliberate fault for the children to run (`FAULT=name`; the negative controls of NET-SPEC 12.4).
fn start_full_opts(dhcp: bool, fault: Option<&[u8]>) -> Result<Option<Full>, Detail> {
    start_full_env(dhcp, fault, Vec::new())
}

/// A stack whose netd job has a limit of `pages` pages (`NETD_PAGES`): netd's pool is a share of the job's room, so this is a small machine.
fn start_full_small(pages: u64) -> Result<Option<Full>, Detail> {
    let mut v = b"NETD_PAGES=".to_vec();
    v.extend_from_slice(alloc::format!("{pages}").as_bytes());
    start_full_env(false, None, vec![v])
}

/// `extra`: more environment for `netsup`.
fn start_full_env(
    dhcp: bool,
    fault: Option<&[u8]>,
    extra: Vec<Vec<u8>>,
) -> Result<Option<Full>, Detail> {
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let bi = boot_image_vmo()?;
    let root_j = root_job()?;
    let mj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    let sj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    let rj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    sys::handle_close(root_j);
    let (mine, theirs) = channel()?;
    let res_dup = ok(sys::handle_duplicate(res, Rights::SAME.0), "dup resource")?.a1 as u64;
    let bi_dup = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup image")?.a1 as u64;
    let mgr = spawn_prog(
        bi,
        b"bin/devmgr",
        &[b"devmgr"],
        vec![
            (Role::Resource, 0),
            (Role::BootImage, 1),
            (Role::Job, 2),
            (Role::ServiceDevmgr, 3),
        ],
        &[
            res_dup,
            bi_dup,
            ok(
                sys::handle_duplicate(mj, Rights::SAME.0),
                "dup the manager's job",
            )?
            .a1 as u64,
            theirs,
        ],
        mj,
    )?;
    let (sup_dm, mgr_end) = channel()?;
    let req = proto::devmgr::encode_connect(1).unwrap();
    ensure_eq!(
        st(sys::channel_write(
            mine,
            req.as_ptr(),
            req.len(),
            &mgr_end,
            1
        )),
        Some(S::Ok),
        "connect a second client"
    );
    ensure_eq!(
        st(sys::object_wait(
            mine,
            sig::READABLE,
            sys::clock_get() + 5000
        )),
        Some(S::Ok),
        "the manager answers the connect"
    );
    let mut rb = [0u8; 16];
    sys::channel_read(mine, rb.as_mut_ptr(), 16, core::ptr::null_mut(), 0);
    // the registry
    let (off, len) = image_entry(bi, b"bin/registryd")?;
    let image = rt::spawn::ImageRef {
        vmo: bi,
        offset: off,
        len,
    };
    let (reg_mine, reg_theirs) = channel()?;
    let s = Startup::with(&[b"registryd"], &[], &[], &[(Role::ServiceRegistry, 0)]).unwrap();
    let reg = image
        .spawn_in(
            &s.encode_inline().map_err(|_| msg_at(line!()))?,
            &[reg_theirs],
            rj,
        )
        .map_err(|_| msg_at(line!()))?;
    let mut root = Fs::new(reg_mine);
    let publish_conn = root.clone_conn(prt::ALL).map_err(|e| msg_e(e, line!()))?;
    // the random service: a second client of the device manager, and a registry connection that can publish `random`
    let rng_pub = root.clone_conn(prt::ALL).map_err(|e| msg_e(e, line!()))?;
    // the random service runs in a job of its own, which its claim limits and charges: its connection is bound to it
    let (gj, rng_dm) = rngd_job_and_conn(sj, mine, 2)?;
    let rng = spawn_prog(
        bi,
        b"bin/rngd",
        &[b"rngd"],
        vec![(Role::ServiceDevmgr, 0), (Role::ServiceRegistry, 1)],
        &[rng_dm, rng_pub.ch],
        gj,
    )?;
    sys::handle_close(gj);
    let (ctl, ctl_theirs) = channel()?;
    let bi2 = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup image")?.a1 as u64;
    let mut fault_env: Vec<Vec<u8>> = fault
        .map(|f| vec![[&b"FAULT="[..], f].concat()])
        .unwrap_or_default();
    fault_env.extend(extra);
    let sup = spawn_prog_env(
        bi,
        b"bin/netsup",
        if dhcp {
            &[b"netsup"]
        } else {
            &[b"netsup", b"nodhcp"]
        },
        vec![
            (Role::ServiceDevmgr, 0),
            (Role::BootImage, 1),
            (Role::ServiceInit, 2),
            (Role::ServiceRegistry, 3),
            (Role::Job, 4),
        ],
        fault_env,
        &[sup_dm, bi2, ctl_theirs, publish_conn.ch, parent_job(sj)?],
        sj,
    )?;
    // a machine without a network device: netsup ends with 13 (NoDevice) before saying anything
    let up = sys::object_wait(sup, sig::TERMINATED, sys::clock_get() + 1500);
    if up.status == 0 {
        let code = sys::process_exit_code(sup).a1 as i64;
        sys::process_kill(rng, -1);
        for h in [sup, mgr, mine, ctl, reg, rng, mj, sj, rj, reg_mine] {
            sys::handle_close(h);
        }
        ensure_eq!(code, 13, "netsup's exit code without a network device");
        return Ok(None);
    }
    Ok(Some(Full {
        mgr,
        mgr_chan: mine,
        sup,
        ctl,
        reg,
        rng,
        root,
        jobs: [mj, sj, rj],
    }))
}

impl Full {
    fn view(&mut self, name: &[u8]) -> Result<Fs, Detail> {
        self.root
            .view(&[name], prt::READ | prt::ENUMERATE)
            .map_err(|e| msg_e(e, line!()))
    }

    /// A connection to a published name, waiting until the stack has published it.
    fn connect(&mut self, name: &[u8]) -> Result<rt::net::Net, Detail> {
        let mut v = self.view(name)?;
        let detail = |e: rt::net::NetError| {
            let mut d = Detail::new();
            let _ = core::fmt::Write::write_fmt(
                &mut d,
                format_args!(
                    "connect {}: {e:?}",
                    core::str::from_utf8(name).unwrap_or("?")
                ),
            );
            d
        };
        let net = rt::net::Net::connect(&mut v, name).map_err(detail)?;
        // (the open returns at once and the registry holds it until the stack has published the name, OD420: the first call waits for that, under
        // this deadline of the test's own, and any answer of the stack, a refusal included, shows it is there)
        match net.info(sys::clock_get() + 15_000) {
            Ok(_) | Err(rt::net::NetError::Stack(_)) => Ok(net),
            Err(e) => Err(detail(e)),
        }
    }

    fn close(self) {
        for p in [self.sup, self.mgr, self.reg, self.rng] {
            sys::process_kill(p, -1);
            let _ = sys::object_wait(p, sig::TERMINATED, sys::clock_get() + 3000);
        }
        for h in [
            self.sup,
            self.mgr,
            self.mgr_chan,
            self.ctl,
            self.reg,
            self.rng,
        ] {
            sys::handle_close(h);
        }
        sys::handle_close(self.root.ch);
        for j in self.jobs {
            let _ = job_settled_within(j, R::Pages, 0, 1500);
            sys::handle_close(j);
        }
    }
}

/// Q2 (static configuration): configure 10.0.2.15/24 through `/svc/net-config` and ping the gateway; the answers are slirp's.
pub fn net_static_config_and_ping_the_gateway() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let cfg = f.connect(b"net-config")?;
        let i = cfg.info(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(!i.configured, "unconfigured to begin with");
        ensure_eq!(i.mtu, 1500, "the MTU");
        cfg.set_config(
            [10, 0, 2, 15],
            [255, 255, 255, 0],
            [10, 0, 2, 2],
            [10, 0, 2, 3],
            t(3000),
        )
        .map_err(|_| msg_at(line!()))?;
        // the link comes up when the driver has attached
        let until = t(8000);
        let mut info = cfg.info(t(3000)).map_err(|_| msg_at(line!()))?;
        while !info.link && sys::clock_get() < until {
            nap(20)?;
            info = cfg.info(t(3000)).map_err(|_| msg_at(line!()))?;
        }
        ensure!(info.link && info.configured, "link up and configured");
        ensure_eq!(info.mac, OUR_MAC, "the MAC the driver read from the device");
        ensure_eq!(info.addr, [10, 0, 2, 15], "the address");
        // a normal client pings the gateway
        let net = f.connect(b"net")?;
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        let mut got = 0;
        for seq in 1..=5u16 {
            let data = [seq as u8; 32];
            if let Ok(r) = echo.ping([10, 0, 2, 2], seq, &data, t(1500)) {
                ensure_eq!(
                    (r.seq, r.src),
                    (seq, [10, 0, 2, 2]),
                    "the reply's sequence and source"
                );
                ensure_eq!(r.payload, data.to_vec(), "the reply echoes the data");
                got += 1;
            }
        }
        ensure!(
            got >= 4,
            "at least four of five echo requests were answered ({got})"
        );
        let arp = cfg.arp(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            arp.iter()
                .any(|e| e.0 == [10, 0, 2, 2] && e.1 == [0x52, 0x55, 10, 0, 2, 2]),
            "the gateway is in the ARP table with slirp's MAC"
        );
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(stats.iter().any(|s| s.1 > 0), "the counters moved");
        Ok(())
    })();
    f.close();
    r
}

/// The program `udpecho` on a port below 1024, which `libos.so` asks of `/svc/net-priv` (DL8): with that name in its view it listens, with `/svc/net` alone it
/// cannot.
fn udpecho_low_port(f: &mut Full) -> Outcome {
    let args: &[&[u8]] = &[b"udpecho", b"1023"];
    let (code, out) = run_with_svc(f, b"bin/udpecho", args, vec![], 10_000)?;
    ensure_eq!(code, 4, "a low port with /svc/net alone is refused");
    ensure!(!contains(&out, b"listening"), "and it does not listen");
    let (p, out) = spawn_with_view(f, b"net-priv", b"bin/udpecho", args, vec![])?;
    // (it listens until it is killed: its first line says it bound)
    let (code, out) = finish_with_svc(p, out, 3000)?;
    ensure!(
        contains(&out, b"udpecho: listening on 1023") && code == -9999,
        "with /svc/net-priv it listens (exit {code})"
    );
    Ok(())
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Q4 (the guest side): `udpecho` on port 7777 through the real stack. The harness's host-side client (the host's own UDP
/// stack, through QEMU's `hostfwd`) sends it datagrams and checks what comes back; this test echoes until the host says stop.
pub fn net_udp_echo_through_hostfwd() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let cfg = f.connect(b"net-config")?;
        cfg.set_config(
            [10, 0, 2, 15],
            [255, 255, 255, 0],
            [10, 0, 2, 2],
            [10, 0, 2, 3],
            t(3000),
        )
        .map_err(|_| msg_at(line!()))?;
        let net = f.connect(b"net")?;
        let udp = net
            .open_udp(7777, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(udp.port, 7777, "the port asked for");
        // (until the host has a reason to send, wait for the link: the stack's first frame lets slirp learn our address)
        let until = t(8000);
        loop {
            let i = cfg.info(t(3000)).map_err(|_| msg_at(line!()))?;
            if i.link || sys::clock_get() > until {
                break;
            }
            nap(20)?;
        }
        udpecho_low_port(&mut f)?;
        sys::debug_write(b"s8: udpecho ready\n");
        let end = sys::clock_get() + 60_000;
        let mut echoed = 0u32;
        let mut flood_checked = false;
        while sys::clock_get() < end {
            match udp.recv(t(1000)) {
                Ok(d) if d.payload == b"##stall" => {
                    // Q8: stop reading while the host floods this endpoint: the stack must stay responsive, bound its
                    // memory (drop and count) and never wait for us
                    let mut probe = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
                    let mut answered = 0;
                    for seq in 0..3u16 {
                        if probe.ping([10, 0, 2, 2], seq, b"alive", t(700)).is_ok() {
                            answered += 1;
                        }
                        nap(300)?;
                    }
                    ensure!(answered >= 2, "the stack still answers pings while an endpoint is flooded and stalled ({answered} of 3)");
                    // drain what was queued, then take the host's tail datagram: the count of what was dropped rides on the
                    // next datagram delivered (7.2), which the host sends once the flood is over
                    let (mut n, mut dropped) = (0u32, 0u64);
                    while let Ok(d) = udp.recv(t(8000)) {
                        n += 1;
                        dropped += u64::from(d.dropped);
                        if d.payload == b"##tail" {
                            break;
                        }
                    }
                    ensure!(n > 0 && n < 3000, "some of the flood was delivered and not all ({n} delivered, dropped {dropped})");
                    ensure!(dropped > 0, "the endpoint's dropped count says datagrams were discarded ({dropped}; {n} delivered; tail seen: {})", flood_checked);
                    let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
                    ensure!(
                        counter(&stats, "udp_delivered") >= u64::from(n),
                        "the counters agree"
                    );
                    udp.send_to(d.src, d.port, b"##drained")
                        .map_err(|_| msg_at(line!()))?;
                    flood_checked = true;
                }
                Ok(d) => {
                    let stop = d.payload == b"##stop";
                    udp.send_to(d.src, d.port, &d.payload)
                        .map_err(|_| msg_at(line!()))?;
                    echoed += 1;
                    if stop {
                        nap(200)?; // let the reply leave
                        break;
                    }
                }
                Err(rt::net::NetError::TimedOut) => {}
                Err(_) => return Err(msg_at(line!())),
            }
        }
        ensure!(flood_checked, "the flood test ran");
        ensure!(
            echoed >= 200,
            "the host's datagrams arrived and were echoed ({echoed})"
        );
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(stats.iter().any(|s| s.1 > 0), "the counters moved");
        Ok(())
    })();
    f.close();
    r
}

/// The value of the named counter in a `GetStats` answer.
fn counter(stats: &[(u16, u64)], name: &str) -> u64 {
    let id = netcore::Counters::default()
        .pairs()
        .iter()
        .find(|p| p.1 == name)
        .map(|p| p.0);
    id.and_then(|id| stats.iter().find(|s| s.0 == id))
        .map_or(0, |s| s.1)
}

/// Q3: the DHCP client configures the interface from QEMU's own server (an independent implementation), and the S8 "ping the
/// gateway" acceptance then holds over the real flow; a ping to an address nobody answers for gets no reply after exactly three
/// ARP requests.
pub fn net_dhcp_configures_the_interface() -> Outcome {
    let Some(mut f) = start_full_with(true)? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let net = f.connect(b"net")?;
        let until = t(25_000);
        let mut info = net.info(t(3000)).map_err(|_| msg_at(line!()))?;
        while !info.configured && sys::clock_get() < until {
            nap(100)?;
            info = net.info(t(3000)).map_err(|_| msg_at(line!()))?;
        }
        ensure!(
            info.configured,
            "the interface was configured by DHCP within 25 s"
        );
        ensure_eq!(
            (info.addr, info.mask, info.gateway, info.dns),
            (
                [10, 0, 2, 15],
                [255, 255, 255, 0],
                [10, 0, 2, 2],
                [10, 0, 2, 3]
            ),
            "what QEMU's server leases"
        );
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        let mut got = 0;
        for seq in 1..=5u16 {
            if echo
                .ping([10, 0, 2, 2], seq, &[seq as u8; 16], t(1500))
                .is_ok()
            {
                got += 1;
            }
        }
        ensure!(
            got >= 4,
            "the gateway answers pings after DHCP ({got} of 5)"
        );
        ensure!(
            echo.ping([10, 0, 2, 3], 9, b"dns", t(1500)).is_ok(),
            "slirp's DNS address answers pings too"
        );
        // nobody answers for 10.0.2.99: three ARP requests, then NoRoute, and no echo reply
        let cfg = f.connect(b"net-config")?;
        let before = counter(
            &cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?,
            "arp_requests_sent",
        );
        let r = echo.ping([10, 0, 2, 99], 1, b"x", t(6000));
        ensure!(r.is_err(), "no reply from an address nobody answers for");
        let after = counter(
            &cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?,
            "arp_requests_sent",
        );
        ensure_eq!(after - before, 3, "exactly three ARP requests");
        Ok(())
    })();
    f.close();
    r
}

/// IOMMU11 (IOMMU-SPEC 4.1 and 9, NET-DESIGN's 2026-11-25 amendment): the transmit pool is read-only for the network device, and no
/// process learns a physical address. `netsup` in its `stackless rig` mode claims the function for a job of the test's (which pays for
/// the 130 pages of the pools and the queue memory) and hands the test exactly the handles a driver gets; the test is that driver,
/// with no stack behind it. The driver cannot map the transmit pool read-write for the device, nor map the stack's pool views into the
/// domain at all, nor read the domain's faults; then it posts a transmit slot's I/O address as a receive buffer, sends an ARP request
/// for slirp's gateway, and the device's write of the answer faults: the slot's bytes stay as they were, and the one fault names the
/// network function and reaches `netsup` (the domain's control handle).
pub fn net_device_cannot_write_the_transmit_pool() -> Outcome {
    use virtio::Transport;
    const BAR_VA: u64 = RING_VA + 0x40_0000;
    const Q_VA: u64 = RING_VA + 0x50_0000;
    const NET_RID: u64 = 0x38;
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let bi = boot_image_vmo()?;
    let root = root_job()?;
    let mj = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    let sj = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    let cj = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    sys::handle_close(root);
    let (mgr, mine, sup_end) = start_mgr(res, bi, mj)?;
    let mgr_pages0 = job_use(mj, R::Pages)?.0;
    let (parent, parent_theirs) = channel()?;
    let bi2 = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup image")?.a1 as u64;
    let sup = spawn_prog(
        bi,
        b"bin/netsup",
        &[b"netsup", b"stackless", b"rig"],
        vec![
            (Role::ServiceDevmgr, 0),
            (Role::BootImage, 1),
            (Role::ServiceInit, 2),
            (Role::Job, 3),
        ],
        &[sup_end, bi2, parent_theirs, parent_job(cj)?],
        sj,
    )?;
    let mut hs = [0u64; 10];
    let mut held: Vec<u64> = Vec::new();
    let me = me()?;
    let r = (|| -> Outcome {
        let w = sys::object_wait(
            parent,
            sig::READABLE | sig::PEER_CLOSED,
            sys::clock_get() + 5000,
        );
        ensure_eq!(st(w), Some(S::Ok), "netsup answers");
        let mut b = vec![0u8; 512];
        let r = sys::channel_read(parent, b.as_mut_ptr(), b.len(), hs.as_mut_ptr(), 10);
        ensure_eq!(st(r), Some(S::Ok), "netsup hands over the driver's handles");
        held.extend_from_slice(&hs[..r.a2]);
        ensure_eq!(
            r.a2,
            10,
            "the driver's eight handles and the stack's two pool views"
        );
        let (_, status, c) =
            proto::devmgr::decode_claim_pci_reply(&b[..r.a1]).map_err(|_| msg_at(line!()))?;
        ensure_eq!(status, proto::devmgr::Status::Ok, "the claim");
        let c = c.ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(
            (c.vendor, c.device, c.dma_pages.to_vec()),
            (0x1af4, 0x1041, vec![2, 64, 64]),
            "virtio-net-pci, with its queue memory and two pools"
        );
        let [bar, dom, q, rx, tx, _, _, _, srx, stx] = hs;
        // the charge: the claimant's job pays for the pools and the queue memory, the manager's does not
        let (cj_pages, _) = job_use(cj, R::Pages)?;
        ensure!(
            cj_pages >= 130,
            "the claimant's job pays for the 130 pages of DMA memory (it holds {cj_pages})"
        );
        let mgr_grew = job_use(mj, R::Pages)?.0.saturating_sub(mgr_pages0);
        ensure!(
            mgr_grew < 130,
            "the manager's job does not pay for the claim (it grew by {mgr_grew} pages)"
        );
        // the stack's views cannot be mapped into the domain, and the driver's pools cannot be mapped into a process
        for h in [srx, stx] {
            ensure_eq!(
                st(sys::iodomain_map(dom, h, 0, 64, 1)),
                Some(S::AccessDenied),
                "iodomain_map with the stack's pool handle"
            );
        }
        for h in [rx, tx] {
            ensure_eq!(
                st(sys::process_map(me, h, RX_VA, 0, 4096, PF_R)),
                Some(S::AccessDenied),
                "process_map of the driver's pool handle"
            );
        }
        // the driver's domain handle maps and unmaps, nothing more: the faults are the supervisor's to read
        ensure_eq!(
            st(sys::iodomain_fault_read(dom)),
            Some(S::AccessDenied),
            "the driver reads the domain's faults"
        );
        ensure_eq!(
            st(sys::iodomain_grant_vector(dom, 0)),
            Some(S::AccessDenied),
            "the driver grants a vector"
        );
        ensure_eq!(
            st(sys::iodomain_destroy(dom)),
            Some(S::AccessDenied),
            "the driver destroys the domain"
        );
        // IO4: the transmit pool is read-only for the device
        ensure_eq!(
            st(sys::iodomain_map(dom, tx, 0, 64, 3)),
            Some(S::AccessDenied),
            "the transmit pool mapped read-write for the device"
        );
        let tx_io = ok(
            sys::iodomain_map(dom, tx, 0, 64, 1),
            "map the transmit pool read-only",
        )?
        .a1 as u64;
        let q_io = ok(sys::iodomain_map(dom, q, 0, 2, 3), "map the queue memory")?.a1 as u64;
        let m = sys::process_map(me, bar, BAR_VA, 0, c.bar_bytes, PF_R | PF_W);
        ensure_eq!(st(m), Some(S::Ok), "map the BAR VMO");
        map_here(q, Q_VA, 2, PF_R | PF_W)?;
        map_here(srx, RX_VA, 64, PF_R)?;
        map_here(stx, TX_VA, 64, PF_R | PF_W)?;
        for i in 0..1024 {
            wr64(Q_VA + 8 * i, 0);
        }
        // slot 3: a pattern; slot 5: the frame to send (the 12-byte virtio-net header, all zero, then an ARP request)
        let slot = |k: u64| TX_VA + k * 2048;
        for i in 0..2048u64 {
            // SAFETY: TX_VA maps the transmit pool read-write here (64 pages), and slot 3 is inside it.
            unsafe { core::ptr::write_volatile((slot(3) + i) as *mut u8, (i * 13 + 7) as u8) };
        }
        let frame = arp_request_frame([10, 0, 2, 2]);
        let mut sent = vec![0u8; 12];
        sent.extend_from_slice(&frame);
        for (i, &v) in sent.iter().enumerate() {
            // SAFETY: as above, slot 5.
            unsafe { core::ptr::write_volatile((slot(5) + i as u64) as *mut u8, v) };
        }
        let mut t = virtio::PciTransport::new(
            VaRegs,
            virtio::PciLocations {
                common: BAR_VA + u64::from(c.common.0),
                notify: BAR_VA + u64::from(c.notify.0),
                notify_len: u64::from(c.notify.1),
                notify_multiplier: c.notify_multiplier,
                isr: BAR_VA + u64::from(c.isr.0),
                device: (c.device_cfg.1 != 0).then(|| {
                    (
                        BAR_VA + u64::from(c.device_cfg.0),
                        u64::from(c.device_cfg.1),
                    )
                }),
            },
        );
        let entry = |what: u16| c.irq(what).map(|(_, e)| e).ok_or_else(|| msg_at(line!()));
        let t0 = sys::clock_get();
        vio(t.reset(&mut || sys::clock_get() < t0 + 1000), "reset")?;
        vio(t.negotiate(virtio::feature::REQUIRED), "negotiate")?;
        vio(
            t.set_config_vector(entry(proto::devmgr::IRQ_CONFIG)?),
            "the configuration vector",
        )?;
        let mut rxq = vio(virtio::SplitQueue::new(8, q_io, 4096), "the receive queue")?;
        let mut txq = vio(
            virtio::SplitQueue::new(8, q_io + 4096, 4096),
            "the transmit queue",
        )?;
        vio(t.setup_queue(0, 8, rxq.addresses(), entry(0)?), "queue 0")?;
        vio(t.setup_queue(1, 8, txq.addresses(), entry(1)?), "queue 1")?;
        t.driver_ok();
        let faults0 = sys::debug_stat(150);
        let mut rx_mem = PageMem(Q_VA);
        let mut tx_mem = PageMem(Q_VA + 4096);
        let rx_buf = tx_io + 3 * 2048;
        // the frame first (the device reads it from the read-only pool), so nothing unsolicited can fault the device before it sends
        let head = vio(
            txq.add(
                &mut tx_mem,
                &[virtio::Buf {
                    addr: tx_io + 5 * 2048,
                    len: sent.len() as u32,
                    device_writes: false,
                }],
                true,
            ),
            "post the frame",
        )?;
        t.notify(1);
        let until = sys::clock_get() + 3000;
        loop {
            if let Some((id, _)) = vio(txq.take_used(&tx_mem), "the transmit used ring")? {
                ensure_eq!(id, head, "the device sent the frame");
                break;
            }
            ensure!(
                sys::clock_get() < until,
                "the device never sent the frame (it reads the read-only pool)"
            );
            rt::io::nap(2);
        }
        // then a transmit slot's I/O address as a receive buffer: the device may read it, never write it (QEMU holds slirp's answer
        // until a receive buffer exists)
        vio(
            rxq.add(
                &mut rx_mem,
                &[virtio::Buf {
                    addr: rx_buf,
                    len: 2048,
                    device_writes: true,
                }],
                true,
            ),
            "post the receive buffer",
        )?;
        t.notify(0);
        // slirp answers; the device's write of the answer into the read-only slot faults, and the supervisor reads the record
        let w = sys::object_wait(parent, sig::READABLE, sys::clock_get() + 3000);
        ensure_eq!(
            st(w),
            Some(S::Ok),
            "netsup reports a fault on the network's domain"
        );
        let mut fb = [0u8; 32];
        let r = sys::channel_read(parent, fb.as_mut_ptr(), 32, core::ptr::null_mut(), 0);
        ensure_eq!(st(r), Some(S::Ok), "read the fault report");
        ensure!(
            r.a1 == 21 && &fb[..5] == b"fault",
            "a fault report ({} bytes)",
            r.a1
        );
        let word = u64::from_le_bytes(fb[5..13].try_into().map_err(|_| msg_at(line!()))?);
        let iova = u64::from_le_bytes(fb[13..21].try_into().map_err(|_| msg_at(line!()))?);
        ensure_eq!((word >> 16) & 0xffff, 2, "the fault is a device write");
        ensure_eq!(
            iova & !0xfff,
            rx_buf & !0xfff,
            "the fault is at the transmit slot posted as a receive buffer"
        );
        ensure!(
            sys::debug_stat(150) > faults0,
            "the kernel counted the fault"
        );
        ensure_eq!(
            sys::debug_stat(153),
            NET_RID,
            "the fault names the network function (00:07.0)"
        );
        // the slot's bytes are as they were (QEMU may still complete the receive: its write went through a bounce buffer whose
        // write-back the IOMMU refused, so the fault and the bytes are the proof, not the used ring)
        for i in 0..2048u64 {
            // SAFETY: as above.
            let v = unsafe { core::ptr::read_volatile((slot(3) + i) as *const u8) };
            ensure_eq!(v, (i * 13 + 7) as u8, "byte {i} of the transmit slot");
        }
        t.set_status(0);
        Ok(())
    })();
    for va in [BAR_VA, Q_VA, RX_VA, TX_VA] {
        sys::process_unmap(me, va);
    }
    for h in held {
        sys::handle_close(h);
    }
    // the supervisor ends when we go; the claim is dropped with its connection, and the charge comes back
    sys::handle_close(parent);
    let ended = wait_ended(sup, 3000);
    // (T308: no kernel event: the claim's charge comes back when the manager drops the claim, in its own time)
    let settled = usage_settles(cj, R::Pages, 0, 3000);
    sys::process_kill(mgr, -1);
    let _ = sys::object_wait(mgr, sig::TERMINATED, sys::clock_get() + 3000);
    for h in [sup, mgr, mine, me, mj, sj, cj, res] {
        sys::handle_close(h);
    }
    r?;
    ended?;
    settled
}

// ---- confinement and supervision ----

/// `netsup`'s control channel: `Status` as `(running, restarts, last_exit)` for the driver, the stack and the DHCP client, then whether
/// the network is marked down and the driver generation.
/// What `Status` says: per child (running, restarts, last exit code), then down and the generation.
type SupStatus = ([(bool, u32, i32); 3], bool, u64);

/// One request on `netsup`'s control channel, a `channel_call` made once (OD421): the reply is the call's own, by the kernel's reply id. `None` on a timeout.
fn sup_call(f: &Full, op: u8, extra: &[u8]) -> Option<Vec<u8>> {
    static TXID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0x5000);
    let txid = TXID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut req = txid.to_le_bytes().to_vec();
    req.extend_from_slice(&[op, 0, 0, 0]);
    req.extend_from_slice(extra);
    let mut b = [0u8; 128];
    let (n, _) = rt::rpc::call(f.ctl, &req, &[], &mut b, &mut [], sys::clock_get() + 3000).ok()?;
    Some(b[..n].to_vec())
}

fn sup_status(f: &Full) -> Option<SupStatus> {
    let b = sup_call(f, 1, &[])?;
    if b.len() < 8 + 27 + 9 {
        return None;
    }
    let mut kids = [(false, 0u32, 0i32); 3];
    for (i, k) in kids.iter_mut().enumerate() {
        let o = 8 + i * 9;
        *k = (
            b[o] != 0,
            u32::from_le_bytes(b[o + 1..o + 5].try_into().ok()?),
            i32::from_le_bytes(b[o + 5..o + 9].try_into().ok()?),
        );
    }
    Some((
        kids,
        b[35] != 0,
        u64::from_le_bytes(b[36..44].try_into().ok()?),
    ))
}

/// The device side of `netsup`'s `Status` (IOMMU11): the re-claims it made, the driver job's I/O-mapped pages just after the last
/// one (before the new driver mapped anything), its I/O-mapped pages and vectors now, and the device work only the driver's safety
/// poll found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SupDevice {
    reclaims: u32,
    io_pages_after_reclaim: u64,
    io_pages: u64,
    vectors: u64,
    poll_found: u64,
    /// The driver job's processes, and the limits the manager set on its I/O-mapped pages and vectors.
    drv_procs: u64,
    io_limit: u64,
    vec_limit: u64,
}

fn sup_device(f: &Full) -> Option<SupDevice> {
    let b = sup_call(f, 1, &[])?;
    if b.len() < 44 + 60 {
        return None;
    }
    let u64_at = |o: usize| Some(u64::from_le_bytes(b[o..o + 8].try_into().ok()?));
    Some(SupDevice {
        reclaims: u32::from_le_bytes(b[44..48].try_into().ok()?),
        io_pages_after_reclaim: u64_at(48)?,
        io_pages: u64_at(56)?,
        vectors: u64_at(64)?,
        poll_found: u64_at(72)?,
        drv_procs: u64_at(80)?,
        io_limit: u64_at(88)?,
        vec_limit: u64_at(96)?,
    })
}

/// Ask `netsup` to kill and restart a child (0 driver, 1 stack, 2 DHCP client).
/// `false`: no reply to this request in time (a failed supervisor: nothing resends the request).
fn sup_restart(f: &Full, child: u8) -> bool {
    sup_call(f, 2, &[child]).is_some()
}

fn configure_static(cfg: &mut rt::net::Net) -> Outcome {
    cfg.set_config(
        [10, 0, 2, 15],
        [255, 255, 255, 0],
        [10, 0, 2, 2],
        [10, 0, 2, 3],
        sys::clock_get() + 3000,
    )
    .map_err(|_| msg_at(line!()))?;
    let until = sys::clock_get() + 8000;
    loop {
        let i = cfg
            .info(sys::clock_get() + 3000)
            .map_err(|_| msg_at(line!()))?;
        if i.link || sys::clock_get() > until {
            return Ok(());
        }
        nap(20)?;
    }
}

/// Q7 and Q10: a service class confines a client; authority is the name a program's view contains; an endpoint lives exactly as long
/// as its channel.
pub fn net_clients_are_confined() -> Outcome {
    use rt::net::NetError::Stack;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let refused = pn_status(2);
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        // Q7: the normal class
        let mut net = f.connect(b"net")?;
        ensure_eq!(
            net.open_udp(80, 0, t(3000)).err(),
            Some(Stack(refused)),
            "port 80 on /svc/net"
        );
        ensure_eq!(
            net.open_udp(7001, proto::net::oflags::BROADCAST, t(3000))
                .err(),
            Some(Stack(refused)),
            "broadcast on /svc/net"
        );
        ensure_eq!(
            net.open_udp(7001, proto::net::oflags::SRC_ANY, t(3000))
                .err(),
            Some(Stack(refused)),
            "source 0.0.0.0 on /svc/net"
        );
        ensure_eq!(
            net.set_config([1, 2, 3, 4], [255, 0, 0, 0], [0; 4], [0; 4], t(3000))
                .err(),
            Some(Stack(refused)),
            "SetConfig on /svc/net"
        );
        ensure_eq!(
            net.arp(t(3000)).err(),
            Some(Stack(refused)),
            "the ARP table needs the configure class"
        );
        ensure!(net.info(t(3000)).is_ok(), "Info is for everyone");
        // the privileged class
        let privileged = f.connect(b"net-priv")?;
        let p80 = privileged.open_udp(80, 0, t(3000));
        ensure!(p80.is_ok(), "port 80 on /svc/net-priv");
        ensure!(
            privileged
                .open_udp(
                    7002,
                    proto::net::oflags::BROADCAST | proto::net::oflags::SRC_ANY,
                    t(3000)
                )
                .is_ok(),
            "broadcast and source 0.0.0.0 on /svc/net-priv"
        );
        ensure_eq!(
            privileged
                .set_config([1, 2, 3, 4], [255, 0, 0, 0], [0; 4], [0; 4], t(3000))
                .err(),
            Some(Stack(refused)),
            "but not SetConfig"
        );
        // the configure class opens no endpoints
        ensure_eq!(
            cfg.open_udp(7003, 0, t(3000)).err(),
            Some(Stack(refused)),
            "Open on /svc/net-config"
        );
        ensure_eq!(
            cfg.open_echo(t(3000)).err(),
            Some(Stack(refused)),
            "an echo endpoint on /svc/net-config"
        );
        // a program whose view lacks a name cannot open it
        let mut only_net = f.view(b"net")?;
        ensure!(
            only_net
                .open(b"net-priv", 0, proto::file::rights::READ)
                .is_err(),
            "a view without /svc/net-priv cannot open it"
        );
        // (Q6, the account's limit, is `net_stream_quotas_and_bad_handles`: an account has no count any more)
        // Q10: a closed endpoint frees its port at once
        let first = privileged
            .open_udp(7010, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            privileged.open_udp(7010, 0, t(3000)).err(),
            Some(Stack(pn_status(3))),
            "a bound port is in use"
        );
        drop(first);
        let mut ok2 = false;
        for _ in 0..50 {
            if privileged.open_udp(7010, 0, t(3000)).is_ok() {
                ok2 = true;
                break;
            }
            nap(20)?;
        }
        ensure!(
            ok2,
            "the port is free again after the endpoint's channel closed"
        );
        drop(p80);
        // S8 follow-up item 1 (kinds 3 and 4 are streams since S9): a request with two handles is BadRequest, an
        // unknown kind is BadRequest, and none of them leaves a handle or a connection behind
        let open = |net: &mut rt::net::Net, kind: u16, n_handles: usize| -> Result<i32, Detail> {
            let mut mine = Vec::new();
            let mut theirs = Vec::new();
            for _ in 0..n_handles {
                let c = sys::channel_create();
                ensure_eq!(c.status, 0, "channel_create");
                mine.push(c.a1 as u64);
                theirs.push(c.a2 as u64);
            }
            let req = proto::net::Request::Open {
                kind,
                local_port: 0,
                local_addr: [0; 4],
                oflags: 0,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            };
            let r = net.call_with(&req, &theirs, t(3000));
            // the stack closed what it was sent: our ends see the peer gone
            for &m in &mine {
                let w = sys::object_wait(m, sig::PEER_CLOSED, t(3000));
                ensure_eq!(w.status, 0, "the stack closed the handle it was sent");
                sys::handle_close(m);
            }
            match r {
                Ok((s, _)) => Ok(s),
                Err(_) => Err(msg_at(line!())),
            }
        };
        let bad = pn_status(1);
        for kind in [0u16, 5, 99] {
            ensure_eq!(open(&mut net, kind, 1)?, bad, "unknown kind {kind}");
        }
        ensure_eq!(open(&mut net, 1, 2)?, bad, "UDP with two handles");
        ensure_eq!(
            open(&mut net, 3, 2)?,
            bad,
            "a stream endpoint with two handles"
        );
        ensure_eq!(open(&mut net, 4, 2)?, bad, "a listener with two handles");
        ensure_eq!(open(&mut net, 4, 1)?, bad, "a listener without a port");
        ensure_eq!(open(&mut net, 1, 0)?, bad, "UDP with no handle");
        let mut once = false;
        for _ in 0..50 {
            if net.open_udp(0, 0, t(3000)).is_ok() {
                once = true;
                break;
            }
            nap(20)?;
        }
        ensure!(once, "the refusals left the account untouched");
        Ok(())
    })();
    f.close();
    r
}

fn pn_status(v: i32) -> i32 {
    v
}

/// FA9 (OD422): the stack's process killed while `netsup`'s job has no room: `netsup` stays up and says the stack is down, restart refused for
/// memory; it does not try again by itself; a restart asked for after the room is back brings the stack up.
pub fn net_a_restart_refused_for_memory_leaves_netsup_running() -> Outcome {
    let Some(mut f) = start_full_with(false)? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let sj = f.jobs[1];
        // (running, refused) of the stack, and whether the network is marked down
        let stack = |f: &Full| -> Result<(bool, bool, bool), Detail> {
            let b = sup_call(f, 1, &[]).ok_or_else(|| msg_at(line!()))?;
            ensure!(b.len() >= 8 + 99, "netsup's status says what was refused");
            Ok((b[8 + 9] != 0, b[8 + 97] != 0, b[35] != 0))
        };
        let restart = |f: &Full| -> Result<i32, Detail> {
            let b = sup_call(f, 2, &[1]).ok_or_else(|| msg_at(line!()))?;
            Ok(i32::from_le_bytes([b[4], b[5], b[6], b[7]]))
        };
        let pages = |n: u64| -> Outcome {
            let mut limits = OPEN_LIMITS;
            limits[2] = n;
            ensure_eq!(
                st(sys::job_set_limits(sj, &limits)),
                Some(S::Ok),
                "set netsup's page limit"
            );
            Ok(())
        };
        ensure_eq!(stack(&f)?, (true, false, false), "up to begin with");
        // (live domains, `debug_stat` 159, and the driver job's I/O-mapped pages and vectors: what a claim left behind would move. The driver
        // maps its pools some time after it is started, and a destroyed domain's vectors are credited in the background.)
        let devices = |f: &Full| -> Result<(u64, u64, u64), Detail> {
            let d = sup_device(f).ok_or_else(|| msg_at(line!()))?;
            Ok((sys::debug_stat(159), d.io_pages, d.vectors))
        };
        let settled = |f: &Full, want: (u64, u64)| -> Result<(u64, u64, u64), Detail> {
            let until = t(5000);
            loop {
                let d = devices(f)?;
                if (d.1, d.2) == want || sys::clock_get() >= until {
                    return Ok(d);
                }
                nap(10)?;
            }
        };
        let before = settled(&f, (130, 3))?;
        ensure_eq!(
            (before.1, before.2),
            (130, 3),
            "the driver has mapped its pools"
        );
        pages(0)?;
        ensure_eq!(restart(&f)?, 0, "the stack is ended");
        let until = t(15_000);
        while stack(&f)? != (false, true, false) {
            ensure!(
                sys::clock_get() < until,
                "the stack is not reported down: restart refused for memory"
            );
            nap(50)?;
        }
        ensure_eq!(
            restart(&f)?,
            S::NoMemory.code(),
            "a restart asked for with no room"
        );
        pages(u64::MAX)?;
        nap(1000)?;
        ensure_eq!(stack(&f)?, (false, true, false), "no retry of its own");
        ensure_eq!(
            settled(&f, (0, 0))?,
            (before.0 - 1, 0, 0),
            "the refused claim leaves no domain, mapping or vector"
        );
        ensure_eq!(restart(&f)?, 0, "the restart asked for");
        ensure_eq!(stack(&f)?, (true, false, false), "the stack is back");
        ensure_eq!(settled(&f, (130, 3))?, before, "one claim again, as before");
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let mut echo = net.open_echo(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            echo.ping([10, 0, 2, 2], 1, b"a", t(3000)).is_ok(),
            "the network works again"
        );
        Ok(())
    })();
    f.close();
    r
}

/// Q11, Q12 and Q13: killing each of the three processes under traffic leaves a working network within a bounded time.
pub fn net_children_restart() -> Outcome {
    let Some(mut f) = start_full_with(true)? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let net = f.connect(b"net")?;
        let until = t(25_000);
        while !net.info(t(3000)).map_err(|_| msg_at(line!()))?.configured
            && sys::clock_get() < until
        {
            nap(100)?;
        }
        ensure!(
            net.info(t(3000)).map_err(|_| msg_at(line!()))?.configured,
            "configured by DHCP"
        );
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            echo.ping([10, 0, 2, 2], 1, b"a", t(2000)).is_ok(),
            "the network works to begin with"
        );
        let (_, down, gen0) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
        ensure!(!down && gen0 >= 1, "the supervisor is up");
        // the device side before the driver's death (IOMMU11): the network's domain is one of the live ones, its driver mapped the
        // 130 pages of the three pools and queue memory, and it has its three vectors
        let dev0 = sup_device(&f).ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(
            (dev0.reclaims, dev0.io_pages, dev0.vectors),
            (0, 130, 3),
            "the first driver's claim, mappings and vectors"
        );
        let (domains0, io_pages0) = (sys::debug_stat(159), sys::debug_stat(160));
        // Q11: kill the driver under a ping loop: pings resume within three seconds, the generation is one higher, the endpoint
        // that was open before still works
        ensure!(sup_restart(&f, 0), "netsup answers the restart");
        let t0 = sys::clock_get();
        let mut seq = 2u16;
        let mut resumed = None;
        while sys::clock_get() < t0 + 6000 {
            if echo.ping([10, 0, 2, 2], seq, b"b", t(700)).is_ok() {
                resumed = Some(sys::clock_get() - t0);
                break;
            }
            seq += 1;
        }
        ensure!(
            resumed.is_some_and(|ms| ms <= 3500),
            "pings resumed within about three seconds of the driver's death ({resumed:?} ms)"
        );
        let (kids, down, gen1) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(gen1, gen0 + 1, "the generation is one higher");
        ensure!(kids[0].0 && !down, "the driver runs again");
        ensure_eq!(kids[0].1, 1, "one restart of the driver");
        // the device side (IOMMU-SPEC 10.2, 10.4; OD166 point 2): the function was re-claimed once; the old domain was destroyed with
        // the dead driver's mappings (its job held no I/O-mapped page just after), a new one exists in its place (as many live
        // domains and I/O-mapped pages as before), the new driver mapped the same pools afresh, and its vectors were granted anew
        let dev1 = sup_device(&f).ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(dev1.reclaims, 1, "one re-claim for the new driver");
        ensure_eq!(
            dev1.io_pages_after_reclaim,
            0,
            "the dead driver's I/O-mapped pages went with its domain"
        );
        // the new driver runs in the job the claim limits and charges (IOMMU-SPEC 9 step 2), under the manager's finite limits
        let until = sys::clock_get() + 3000;
        let mut dev1 = dev1;
        while dev1.drv_procs != 1 && sys::clock_get() < until {
            rt::io::nap(10);
            dev1 = sup_device(&f).ok_or_else(|| msg_at(line!()))?;
        }
        ensure_eq!(
            (dev1.drv_procs, dev1.vec_limit),
            (1, 3),
            "the driver alone in the claim's job, with exactly its three vectors"
        );
        ensure!(
            dev1.io_limit >= 130 && dev1.io_limit != u64::MAX,
            "a finite limit on the driver job's I/O-mapped pages ({})",
            dev1.io_limit
        );
        ensure_eq!(
            (dev1.io_pages, dev1.vectors),
            (130, 3),
            "the new driver mapped the pools afresh, with vectors granted afresh"
        );
        ensure_eq!(
            (sys::debug_stat(159), sys::debug_stat(160)),
            (domains0, io_pages0),
            "one domain destroyed and one made: as many live domains and I/O-mapped pages as before"
        );
        ensure_eq!(
            dev1.poll_found,
            0,
            "traffic flowed by interrupt: nothing was found only by the safety poll"
        );
        // Q13: kill the DHCP client: the address stays (it was applied already) and a new client resumes from the lease
        ensure!(sup_restart(&f, 2), "netsup answers the restart");
        nap(1500)?;
        let i = net.info(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            i.configured && i.addr == [10, 0, 2, 15],
            "the address survives a restart of the DHCP client"
        );
        ensure!(
            sup_status(&f).is_some_and(|s| s.0[2].0),
            "the DHCP client runs again"
        );
        // Q12: kill the stack: the client's endpoint is closed, the registry holds a new open until the stack is back, the address is
        // back with no new DISCOVER (the blob), and pings work again
        ensure!(sup_restart(&f, 1), "netsup answers the restart");
        let t1 = sys::clock_get();
        let mut closed = false;
        while sys::clock_get() < t1 + 3000 {
            if let Err(e) = echo.ping([10, 0, 2, 2], 99, b"c", t(300)) {
                if e == rt::net::NetError::Closed {
                    closed = true;
                    break;
                }
            }
        }
        ensure!(
            closed,
            "the old endpoint's channel was closed when the stack died"
        );
        let net2 = f.connect(b"net")?;
        let i2 = net2.info(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            i2.configured && i2.addr == [10, 0, 2, 15],
            "the address is back without waiting for DHCP"
        );
        let mut echo2 = net2.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        let mut ok = false;
        let t2 = sys::clock_get();
        while sys::clock_get() < t2 + 8000 {
            if echo2.ping([10, 0, 2, 2], 7, b"d", t(700)).is_ok() {
                ok = true;
                break;
            }
        }
        ensure!(ok, "pings work again after the stack's restart");
        // review of S8 (finding 1): after the stack restarted, a later driver restart must still reach the new stack
        ensure!(sup_restart(&f, 0), "netsup answers the restart");
        let t3 = sys::clock_get();
        let mut ok = false;
        while sys::clock_get() < t3 + 8000 {
            if echo2.ping([10, 0, 2, 2], 8, b"e", t(700)).is_ok() {
                ok = true;
                break;
            }
        }
        ensure!(
            ok,
            "pings work after a driver restart that follows a stack restart"
        );
        ensure!(
            sup_status(&f).is_some_and(|s| !s.1),
            "the supervisor is not down after three single restarts"
        );
        Ok(())
    })();
    f.close();
    r
}

/// Q14, Q15 and Q17 (the negative controls of NET-SPEC 12.4): each fault is survived as the contract says.
pub fn net_faults_are_survived() -> Outcome {
    // Q15: the driver publishes a slot out of range: the stack counts the violation, refuses the entry, detaches; the driver is
    // restarted (generation + 1) and the network works again
    let Some(mut f) = start_full_opts(false, Some(b"bad-slot"))? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        // traffic: the first received frame makes the faulty driver publish the bad slot
        let mut ok = false;
        let start = sys::clock_get();
        let mut seq = 1u16;
        while sys::clock_get() < start + 12_000 {
            let _ = echo.ping([10, 0, 2, 2], seq, b"x", t(500));
            seq += 1;
            let (kids, down, gen) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
            ensure!(!down, "the supervisor stays up");
            if gen >= 2 && kids[0].1 >= 1 {
                ok = true;
                break;
            }
        }
        ensure!(ok, "the faulty driver was restarted (a new generation)");
        // (the old stack connection survived the driver's death: same endpoint, pings flow again)
        let mut again = false;
        for _ in 0..20 {
            if echo.ping([10, 0, 2, 2], 900, b"y", t(700)).is_ok() {
                again = true;
                break;
            }
        }
        ensure!(again, "pings flow again after the violation");
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        let violations = stats.last().map(|_| stats[stats.len() - 4].1).unwrap_or(0);
        ensure!(
            violations >= 1,
            "the stack counted the ring violation ({violations})"
        );
        Ok(())
    })();
    f.close();
    r?;
    // Q17: the stack never signals the driver: traffic still flows, within the safety poll
    let Some(mut f) = start_full_opts(false, Some(b"no-doorbell"))? else {
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        let mut got = 0;
        for seq in 1..=10u16 {
            if echo.ping([10, 0, 2, 2], seq, b"z", t(1500)).is_ok() {
                got += 1;
            }
        }
        ensure!(got >= 9, "traffic flows without any doorbell from the stack ({got} of 10): the safety poll covers it");
        Ok(())
    })();
    f.close();
    r?;
    // Q14: a stack that dies on a marked datagram, fed the marker until the supervisor gives up: the network is marked down, and
    // nothing keeps restarting
    let Some(mut f) = start_full_opts(false, Some(b"crash-on-magic"))? else {
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        drop(cfg);
        for round in 0..6 {
            let Ok(net) = f.connect(b"net") else {
                break;
            };
            let Ok(udp) = net.open_udp(0, 0, t(3000)) else {
                break;
            };
            let _ = udp.send_to([10, 0, 2, 2], 9, b"##crash please");
            nap(600)?;
            let (_, down, _) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
            if down {
                break;
            }
            ensure!(round < 5, "the supervisor never gave up");
        }
        let (kids, down, _) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
        ensure!(
            down,
            "the supervisor marked the network down after repeated crashes"
        );
        ensure!(
            kids[1].1 <= 4,
            "a bounded number of restarts ({})",
            kids[1].1
        );
        Ok(())
    })();
    f.close();
    r
}

/// The network benchmark (NET-SPEC 12.3, tier 2 data): the round trip of a ping to the gateway, median and 99th percentile of 200
/// (`##BENCH` lines; measurements, not verdicts). The first numbers are the load the scheduler tasks 11 and 12 will be judged on.
pub fn net_ping_round_trip_is_measured() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let mut echo = net.open_echo(t(3000)).map_err(|_| msg_at(line!()))?;
        // warm up (ARP, link)
        for seq in 0..5u16 {
            let _ = echo.ping([10, 0, 2, 2], seq, b"w", t(1500));
        }
        let mut rtts: Vec<u64> = Vec::new();
        for seq in 0..200u16 {
            let c0 = sys::debug_stat(6);
            if echo
                .ping([10, 0, 2, 2], 100 + seq, &[7u8; 32], t(1500))
                .is_ok()
            {
                rtts.push(counter_ns(sys::debug_stat(6) - c0));
            }
        }
        ensure!(
            rtts.len() >= 150,
            "most pings were answered ({} of 200)",
            rtts.len()
        );
        rtts.sort_unstable();
        let (p50, p99) = (rtts[rtts.len() / 2], rtts[rtts.len() * 99 / 100]);
        println!("##BENCH net_ping_rtt_p50 {p50} ns");
        println!("##BENCH net_ping_rtt_p99 {p99} ns");
        Ok(())
    })();
    f.close();
    r
}

// ---------------------------------------------------------------------------------------------------- S9 streams

use rt::net::NetError;
use rt::net::NetError::Stack;

fn pattern(seed: u32, i: usize) -> u8 {
    (i as u32)
        .wrapping_mul(2654435761)
        .wrapping_add(seed)
        .wrapping_shr(24) as u8
}

/// Read exactly `buf.len()` bytes from `s` (until `deadline`).
fn read_exact(s: &mut rt::net::Stream, buf: &mut [u8], deadline: u64) -> Result<(), NetError> {
    let mut got = 0;
    while got < buf.len() {
        let n = s.read(&mut buf[got..], deadline)?;
        if n == 0 {
            return Err(NetError::Closed);
        }
        got += n;
    }
    Ok(())
}

/// A connected loopback pair on `port`: (client, server, the listener that must stay open).
fn pair(
    net: &mut rt::net::Net,
    port: u16,
) -> Result<(rt::net::Stream, rt::net::Stream, rt::net::Listener), Detail> {
    let t = |n: u64| sys::clock_get() + n;
    let l = net
        .listen_stream(port, 4, 0, t(3000))
        .map_err(|_| msg_at(line!()))?;
    let c = net
        .connect_stream([10, 0, 2, 15], port, 0, 0, 0, t(5000))
        .map_err(|e| {
            let mut d = Detail::new();
            let _ = core::fmt::Write::write_fmt(&mut d, format_args!("connect: {e:?}"));
            d
        })?;
    let s = l.accept(t(5000)).map_err(|_| msg_at(line!()))?;
    Ok((c, s, l))
}

/// FA13 (OD422, OD433): `netd` in a job with four chunks of pages beyond what it started with. The test opens streams, listeners and datagram
/// endpoints until one is refused for memory; the stack refuses and lives: the connections it has still carry bytes, `Query` and `Info` answer,
/// an `Accept` of a connection already queued is served or refused `NO_MEMORY` with the connection left queued; after everything opened is
/// closed, new ones are served again. (The datagrams `##refuse-alloc` and `##allow-alloc` mean something only to the negative control's `netd`,
/// `fault-alloc-refuse-every`, which refuses every allocation between them; this one delivers them.)
pub fn netd_out_of_memory_refuses_and_lives() -> Outcome {
    const ME: [u8; 4] = [10, 0, 2, 15];
    const NO_MEMORY: NetError = NetError::Stack(proto::net::status::NO_MEMORY);
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let sj = f.jobs[1];
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        // what is there before the memory runs short: a stream, a connection queued on its listener, two datagram endpoints
        let (mut c, mut s, l) = pair(&mut net, 7300)?;
        // (on a listener of its own: an accept queue is served oldest first, and the loop below accepts from `l`)
        let lq = net
            .listen_stream(7303, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut queued = net
            .connect_stream(ME, 7303, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        // and what is closed while memory is short: a stream with bytes still to go out, a listener, an endpoint
        let (c_spare, s_spare, l_spare) = pair(&mut net, 7304)?;
        let e_spare = net
            .open_udp(7305, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let a = net
            .open_udp(7301, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let b = net
            .open_udp(7302, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let (base, _) = job_use(sj, R::Pages)?;
        // (its kernel memory is limited from its own figure too: left to be derived from the page limit, an eighth of it, it would follow how many
        // pages the job is charged, which a program's shared text is not, while the kernel memory it uses stays the same: the job would start over its
        // limit, and no port could ever be made again)
        let (kernel, _) = job_use(sj, R::KernelBytes)?;
        let room = 4 * rt::heap::CHUNK_PAGES as u64;
        let mut limits = OPEN_LIMITS;
        limits[2] = base + room;
        limits[6] = kernel + room * 4096 / 8;
        ensure_eq!(
            st(sys::job_set_limits(sj, &limits)),
            Some(S::Ok),
            "netsup's pages are the baseline and four chunks more"
        );
        // (a call after the datagram: the stack has read it when the call is answered)
        let switch = |m: &[u8]| -> Outcome {
            a.send_to(ME, 7302, m).map_err(|_| msg_at(line!()))?;
            a.query(false).map_err(|_| msg_at(line!()))?;
            Ok(())
        };
        switch(b"##refuse-alloc")?;
        let mut streams = Vec::new();
        let mut listeners = Vec::new();
        let mut endpoints = Vec::new();
        let mut refused = Vec::new();
        // (clients whose other end netd dropped for memory: a refusal at the last ACK of the handshake is a dropped segment, which no status
        // says; the client's side stands, and nothing comes to be accepted)
        let mut unanswered = Vec::new();
        let dropped = |cfg: &rt::net::Net| -> Result<u64, Detail> {
            let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
            Ok(counter(&stats, "tcp_no_memory"))
        };
        let mut seen = dropped(&cfg)?;
        for i in 0..1000u16 {
            match net.connect_stream(ME, 7300, 0, 0, 0, t(5000)) {
                Ok(x) => match l.accept(t(1000)) {
                    Ok(y) => streams.push((x, y)),
                    Err(NetError::TimedOut) => {
                        let now = dropped(&cfg)?;
                        ensure!(
                            now > seen,
                            "a connection not accepted was dropped for memory"
                        );
                        seen = now;
                        unanswered.push(x);
                    }
                    Err(e) => refused.push(e),
                },
                Err(e) => refused.push(e),
            }
            match net.listen_stream(8000 + i, 1, 0, t(3000)) {
                Ok(x) => listeners.push(x),
                Err(e) => refused.push(e),
            }
            match net.open_udp(0, 0, t(3000)) {
                Ok(x) => endpoints.push(x),
                Err(e) => refused.push(e),
            }
            if !refused.is_empty() {
                break;
            }
        }
        ensure!(!refused.is_empty(), "netd never ran out of memory");
        for e in &refused {
            ensure_eq!(*e, NO_MEMORY, "a refusal for memory");
        }
        // closes while memory is short: the stream drains, the listener and the endpoint go
        let _ = c_spare.try_write(&[0xa5u8; 4096]);
        drop(c_spare);
        drop(s_spare);
        drop(l_spare);
        drop(e_spare);
        // it lives: what it has still works
        let carries = |c: &mut rt::net::Stream, s: &mut rt::net::Stream| -> Outcome {
            let mut got = [0u8; 3000];
            let sent = [0x5au8; 3000];
            c.write_all(&sent, t(5000)).map_err(|_| msg_at(line!()))?;
            read_exact(s, &mut got, t(5000)).map_err(|_| msg_at(line!()))?;
            ensure!(got == sent, "the bytes sent are the bytes read");
            Ok(())
        };
        carries(&mut c, &mut s)?;
        a.send_to(ME, 7302, b"still").map_err(|_| msg_at(line!()))?;
        let until = t(5000);
        loop {
            let d = b.recv(until).map_err(|_| msg_at(line!()))?;
            if d.payload[..] == b"still"[..] {
                break;
            }
        }
        a.query(false).map_err(|_| msg_at(line!()))?;
        c.query(false).map_err(|_| msg_at(line!()))?;
        ensure!(net.info(t(3000)).is_ok(), "Info answers");
        // the queued connection: served, or refused for memory and still queued
        let early = match lq.accept(t(5000)) {
            Ok(x) => Some(x),
            Err(e) => {
                ensure_eq!(e, NO_MEMORY, "an Accept refused for memory");
                None
            }
        };
        // everything comes back
        drop(streams);
        drop(unanswered);
        drop(listeners);
        drop(endpoints);
        switch(b"##allow-alloc")?;
        let until = t(8000);
        let served = loop {
            match early.is_some() {
                true => break None,
                false => match lq.accept(t(2000)) {
                    Ok(x) => break Some(x),
                    Err(e) => ensure!(sys::clock_get() < until, "the queued connection: {e:?}"),
                },
            }
            nap(20)?;
        };
        let Some(mut q) = early.or(served) else {
            return Err(msg_at(line!()));
        };
        carries(&mut queued, &mut q)?;
        let (mut c2, mut s2, _l2) = loop {
            match pair(&mut net, 7400) {
                Ok(p) => break p,
                Err(_) => ensure!(sys::clock_get() < until, "a new connection is served"),
            }
            nap(20)?;
        };
        carries(&mut c2, &mut s2)?;
        ensure!(net.open_udp(0, 0, t(3000)).is_ok(), "and a new endpoint");
        let (kids, down, _) = sup_status(&f).ok_or_else(|| msg_at(line!()))?;
        ensure!(
            !down && kids.iter().all(|k| k.1 == 0),
            "nothing was restarted"
        );
        Ok(())
    })();
    f.close();
    r
}

/// Streams over loopback: echo in lockstep, a megabyte one way with both ends pumped from this thread, half-close, abort,
/// refusal, the end-of-file rule, bad handles, and the quotas.
pub fn net_streams_over_loopback() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        // ---- lockstep echo: 64 blocks of 4 KiB through the stack and back
        let (mut c, mut s, _l) = pair(&mut net, 7000)?;
        ensure_eq!(
            c.remote(),
            Some(([10, 0, 2, 15], 7000)),
            "the client's view of the connection"
        );
        ensure_eq!(s.local(), Some(([10, 0, 2, 15], 7000)), "the server's view");
        let mut block = [0u8; 4096];
        let mut back = [0u8; 4096];
        let echo0 = sys::debug_stat(6);
        for i in 0..64usize {
            for (k, b) in block.iter_mut().enumerate() {
                *b = pattern(i as u32, k);
            }
            c.write_all(&block, t(5000)).map_err(|_| msg_at(line!()))?;
            read_exact(&mut s, &mut back, t(5000)).map_err(|_| msg_at(line!()))?;
            ensure!(back == block, "block {i} arrived intact at the server");
            s.write_all(&back, t(5000)).map_err(|_| msg_at(line!()))?;
            read_exact(&mut c, &mut back, t(5000)).map_err(|_| msg_at(line!()))?;
            ensure!(back == block, "block {i} came back intact");
        }
        // (14.3: the lockstep round trip of 4 KiB through the stack and back, per round trip)
        println!(
            "##BENCH tcp_echo_rt_4k {} ns",
            counter_ns(sys::debug_stat(6) - echo0) / 64
        );
        // ---- a megabyte one way, both ends pumped from here with immediate deadlines
        let total = 1024 * 1024usize;
        let (mut sent, mut got) = (0usize, 0usize);
        let mut chunk = [0u8; 8192];
        let mut rbuf = [0u8; 8192];
        let until = sys::clock_get() + 60_000;
        let mb0 = sys::debug_stat(6);
        while got < total {
            ensure!(
                sys::clock_get() < until,
                "the megabyte moved in a minute ({sent} sent, {got} received)"
            );
            if sent < total {
                let n = (total - sent).min(chunk.len());
                for (k, b) in chunk[..n].iter_mut().enumerate() {
                    *b = pattern(9, sent + k);
                }
                if let Ok(w) = c.write(&chunk[..n], sys::clock_get()) {
                    sent += w;
                    // (a partial write: the unwritten tail is rewritten next time from the same offset)
                }
            }
            if let Ok(n) = s.read(&mut rbuf, sys::clock_get()) {
                for (k, &b) in rbuf[..n].iter().enumerate() {
                    if b != pattern(9, got + k) {
                        return Err(msg_at(line!()));
                    }
                }
                got += n;
            } else {
                nap(1)?;
            }
        }
        // (14.3: the whole megabyte through loopback, the stack and the IPC with no device)
        println!(
            "##BENCH tcp_loopback_1mib {} ns",
            counter_ns(sys::debug_stat(6) - mb0)
        );
        // ---- half-close both ways: end-of-file is clean only because PeerFin came first
        c.shutdown_write();
        let mut one = [0u8; 8];
        let r = s.read(&mut one, t(5000));
        if !matches!(r, Ok(0)) {
            let mut d = Detail::new();
            let _ = core::fmt::Write::write_fmt(
                &mut d,
                format_args!("server read after the client's shutdown: {r:?}"),
            );
            return Err(d);
        }
        s.write_all(b"still open", t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut ten = [0u8; 10];
        read_exact(&mut c, &mut ten, t(3000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            &ten,
            b"still open",
            "a half-closed connection still carries the other direction"
        );
        s.shutdown_write();
        ensure_eq!(
            c.read(&mut one, t(5000)).map_err(|_| msg_at(line!()))?,
            0,
            "and the client reads the server's"
        );
        drop((c, s));
        // ---- abort: the peer sees a reset, never a clean end
        let (mut c, s, _l2) = pair(&mut net, 7001)?;
        c.abort().map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            s.read(&mut one, t(5000)).err(),
            Some(Stack(proto::net::status::CONN_RESET)),
            "an abort is a reset at the peer"
        );
        let _ = &mut c;
        drop((c, s));
        // ---- write and leave: the stack keeps what was queued and finishes it as an orphan (review 2026-11-15, finding 3)
        let (c, s, _l3) = pair(&mut net, 7002)?;
        let blob: Vec<u8> = (0..60_000usize).map(|i| pattern(5, i)).collect();
        c.write_all(&blob, t(5000)).map_err(|_| msg_at(line!()))?;
        drop(c);
        let mut got = Vec::new();
        let mut piece = [0u8; 4096];
        loop {
            match s.read(&mut piece, t(5000)) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&piece[..n]),
                Err(_) => return Err(msg_at(line!())),
            }
        }
        ensure!(
            got == blob,
            "all 60,000 bytes arrived, and then a clean end of stream ({} bytes)",
            got.len()
        );
        drop(s);
        // ---- refused: nothing listens
        ensure_eq!(
            net.connect_stream([10, 0, 2, 15], 7999, 0, 0, 0, t(5000))
                .err(),
            Some(Stack(proto::net::status::CONN_REFUSED)),
            "connect to a closed port"
        );
        // ---- an unconfigured destination and a port in use
        ensure_eq!(
            net.listen_stream(7000, 1, 0, t(3000)).err(),
            Some(Stack(pn_status(3))),
            "a second listener on the port"
        );
        ensure_eq!(
            net.listen_stream(80, 1, 0, t(3000)).err(),
            Some(Stack(pn_status(2))),
            "a low port needs /svc/net-priv"
        );
        Ok(())
    })();
    f.close();
    r
}

/// NR12 (OD420, NET-SPEC 7.5 as amended): every `rt::net` call takes a deadline and `u64::MAX` is none: the call waits for the stack's answer. A listen, a connect and an
/// accept with no deadline are answered by the stack; a read with no deadline waits longer than any default would (the peer writes 300 ms later) and returns what the
/// stack delivers; and the stack's own answer to a connect to a closed port, its refusal, is the result, not a timeout.
pub fn a_net_call_with_no_deadline_waits_for_the_stack() -> Outcome {
    static WRITER: AtomicU64 = AtomicU64::new(0);
    extern "C" fn write_later(_: usize) -> ! {
        nap_ticks(300);
        // SAFETY: the pointer is of a boxed `Stream` that the test frees only after this thread has ended.
        let s = unsafe { &*(WRITER.load(Ordering::SeqCst) as *const rt::net::Stream) };
        let r = s.write_all(b"late", u64::MAX);
        if r.is_err() {
            // (the reader must not wait for ever for data that will not come: its read ends with the stream)
            let _ = s.abort();
        }
        sys::thread_exit(i32::from(r.is_err()))
    }
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        ensure!(
            net.info(u64::MAX).is_ok(),
            "info with no deadline is answered"
        );
        let l = net
            .listen_stream(7100, 4, 0, u64::MAX)
            .map_err(|_| msg_at(line!()))?;
        let c = net
            .connect_stream([10, 0, 2, 15], 7100, 0, 0, 0, u64::MAX)
            .map_err(|_| msg_at(line!()))?;
        let s = l.accept(u64::MAX).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            net.connect_stream([10, 0, 2, 15], 7101, 0, 0, 0, u64::MAX)
                .err(),
            Some(Stack(proto::net::status::CONN_REFUSED)),
            "the stack's own refusal of a connect to a closed port is the answer"
        );
        let c = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(c));
        WRITER.store(c as u64, Ordering::SeqCst);
        let t = new_thread(write_later, 0)?;
        let t0 = sys::clock_get();
        let mut buf = [0u8; 8];
        let got = s.read(&mut buf, u64::MAX);
        let took = sys::clock_get() - t0;
        sys::object_wait(t, sig::TERMINATED, sys::clock_get() + 5000);
        sys::handle_close(t);
        // SAFETY: the box made above; its writer thread has ended.
        drop(unsafe { alloc::boxed::Box::from_raw(c) });
        ensure_eq!(got, Ok(4), "a read with no deadline waits for the data");
        ensure_eq!(&buf[..4], b"late", "and returns what the stack delivered");
        ensure!(took >= 250, "it waited for the writer ({took} ms)");
        Ok(())
    })();
    f.close();
    r
}

/// A stack whose netd job is this small (`NETD_PAGES`): the pool is a share of what the job has room for, so a few hundred KiB.
const SMALL_NETD_PAGES: u64 = 640;

/// Wait (bounded) for `POOL_USED` to be `want`: closed channels are noticed on the stack's next pass and orphans finish on its timers.
fn pool_used_settles(cfg: &mut rt::net::Net, want: u64, ms: u64) -> Result<u64, Detail> {
    use proto::net::netd_stat::POOL_USED;
    let until = sys::clock_get() + ms;
    loop {
        let used = netd_counter(cfg, POOL_USED)?;
        if used == want || sys::clock_get() >= until {
            return Ok(used);
        }
        nap(50)?;
    }
}

/// Q6 and the stream quotas (NLIM2, NET7, NET13): an account has no count. The pool is the bytes of the stack's memory budget; UDP
/// endpoints and streams open until it is full (`NoBuffers`, for every client, not `Quota`), each costing what the stack says it holds,
/// and closing everything gives every byte back. Then the bad handles of the stream path.
pub fn net_stream_quotas_and_bad_handles() -> Outcome {
    use proto::net::netd_stat::{POOL_BYTES, POOL_USED};
    let Some(mut f) = start_full_small(SMALL_NETD_PAGES)? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let no_buffers = Stack(proto::net::status::NO_BUFFERS);
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let server = f.connect(b"net")?;
        let mut client = f.connect(b"net")?;
        let other = f.connect(b"net")?;
        let pool = netd_counter(&mut cfg, POOL_BYTES)?;
        ensure!(
            (64 * 1024..=4 * 1024 * 1024).contains(&pool),
            "the small stack's pool is a share of its job: {pool}"
        );
        let base = netd_counter(&mut cfg, POOL_USED)?;
        // ---- UDP endpoints: each costs the same whole number of 64-byte units, and the pool bounds the number
        let mut held = Vec::new();
        let mut cost = 0;
        let end = loop {
            match client.open_udp(0, 0, t(3000)) {
                Ok(u) => {
                    held.push(u);
                    if held.len() == 1 {
                        cost = netd_counter(&mut cfg, POOL_USED)? - base;
                        ensure!(
                            cost > 0 && cost % 64 == 0,
                            "an endpoint costs units of 64 bytes: {cost}"
                        );
                    }
                }
                Err(e) => break e,
            }
            ensure!(held.len() <= 6000, "no limit was enforced");
        };
        ensure_eq!(
            end,
            no_buffers,
            "the endpoint beyond the pool is NoBuffers, not Quota"
        );
        let used = netd_counter(&mut cfg, POOL_USED)?;
        ensure_eq!(
            used - base,
            held.len() as u64 * cost,
            "every endpoint charged the same bytes"
        );
        ensure!(
            pool - used < cost,
            "and the pool is full: no room for one more endpoint"
        );
        ensure_eq!(
            other.open_udp(0, 0, t(3000)).err(),
            Some(no_buffers),
            "a second client shares the pool: its endpoint is NoBuffers too"
        );
        // a closed endpoint gives back exactly its bytes, and the next open takes them
        held.pop();
        ensure_eq!(
            pool_used_settles(&mut cfg, used - cost, 3000)?,
            used - cost,
            "closing one endpoint freed exactly its bytes"
        );
        let again = other.open_udp(0, 0, t(3000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            other.open_udp(0, 0, t(3000)).err(),
            Some(no_buffers),
            "and only one"
        );
        drop((held, again));
        ensure_eq!(
            pool_used_settles(&mut cfg, base, 5000)?,
            base,
            "closing every endpoint gives the pool back exactly"
        );
        // ---- streams: loopback pairs with default buffers until the pool is full
        let l = server
            .listen_stream(7100, 16, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let listening = netd_counter(&mut cfg, POOL_USED)?;
        let mut cs = Vec::new();
        let mut ss = Vec::new();
        let mut pair_cost = 0;
        loop {
            let before = netd_counter(&mut cfg, POOL_USED)?;
            match client.connect_stream([10, 0, 2, 15], 7100, 0, 0, 0, t(3000)) {
                Ok(c) => {
                    cs.push(c);
                    // (the pool is full at the server's end: its SYN was dropped, or the handshake's last ACK was refused, and the
                    // connection stayed half-open: the client's end may be up, and no accept ever comes)
                    match l.accept(t(1500)) {
                        Ok(s) => ss.push(s),
                        Err(rt::net::NetError::TimedOut) => {
                            cs.pop();
                            break;
                        }
                        Err(_) => return Err(msg_at(line!())),
                    }
                    if cs.len() == 1 {
                        pair_cost = netd_counter(&mut cfg, POOL_USED)? - before;
                        ensure!(pair_cost > 0, "a pair of streams costs bytes");
                    }
                }
                Err(e) => {
                    ensure!(
                        e == no_buffers || e == rt::net::NetError::TimedOut,
                        "the pair beyond the pool is NoBuffers (or its SYN is dropped by the listener's admission): {e:?}"
                    );
                    break;
                }
            }
            ensure!(cs.len() <= 64, "no limit was enforced");
        }
        ensure!(!cs.is_empty(), "at least one pair fits");
        let full = netd_counter(&mut cfg, POOL_USED)?;
        // (the failed connect gave its bound back)
        ensure!(
            pool - full < pair_cost,
            "no room for one more pair: {} left, a pair is {pair_cost}",
            pool - full
        );
        {
            let line = alloc::format!(
                "s9: pool {pool} base {base} listening {listening} pair {pair_cost} pairs {} full {full}\n",
                cs.len()
            );
            sys::debug_write(line.as_bytes());
        }
        // (a connect that was refused has a charge in flight until its connection is released: one pair more, at most)
        ensure!(
            full - listening <= (cs.len() as u64 + 1) * pair_cost,
            "the pairs cost about what the first cost, buffers at their current size"
        );
        let expected = (pool - listening) / pair_cost;
        ensure!(
            (cs.len() as u64).abs_diff(expected) <= 1,
            "the pairs that fit are the pool over a pair's cost, within one: {} against {expected}",
            cs.len()
        );
        // (the second client gets no pair either: its connect is refused, or, as in the loop above, its end alone still fits in what is left of the pool
        // and the server's does not, so nothing comes to be accepted; which of the two is the remainder's arithmetic, and the pool is a share of what
        // netd's job has free)
        if let Ok(_end) = other.connect_stream([10, 0, 2, 15], 7100, 0, 0, 0, t(2500)) {
            ensure_eq!(
                l.accept(t(1500)).err(),
                Some(rt::net::NetError::TimedOut),
                "a second client shares the pool: no pair of streams for it either"
            );
        }
        // everything comes back: close it all, the orphans finish, and a fresh pair works again
        drop((cs, ss, l));
        ensure_eq!(
            pool_used_settles(&mut cfg, base, 15_000)?,
            base,
            "every byte of the streams, the listener and its posted accepts came back"
        );
        let (c, s, _l) = pair(&mut client, 7101)?;
        drop((c, s));
        // ---- accepts are charged at the SYN, exactly: a posted accept with explicit buffers is taken only when they fit
        // (NLIM3: the buffers are the listener's, 128 KiB each, charged at the handshake's last ACK; a connection the pool cannot hold stays
        // half-open and is never accepted)
        let big = server
            .listen_stream_with(7103, 8, 0, (131_072, 131_072), t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut taken = 0;
        let mut keep = Vec::new();
        let mut kept_servers = Vec::new();
        loop {
            match client.connect_stream([10, 0, 2, 15], 7103, 0, 4096, 4096, t(2500)) {
                Ok(c) => match big.accept(t(1500)) {
                    Ok(s) => {
                        keep.push(c);
                        kept_servers.push(s);
                        taken += 1;
                    }
                    Err(_) => break,
                },
                Err(_) => break,
            }
            ensure!(taken <= 8, "no limit was enforced");
        }
        ensure!(
            taken < 8,
            "the pool took fewer big accepts than were posted: {taken}"
        );
        drop((keep, kept_servers));
        drop(big);
        // ---- bad handles: a channel where a socket belongs, one socket used twice, both ends of one pair
        let _lb = server
            .listen_stream(7102, 2, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let open_raw = |net: &mut rt::net::Net| -> Result<u64, Detail> {
            let c = sys::channel_create();
            ensure_eq!(c.status, 0, "an endpoint channel");
            let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
            let req = proto::net::Request::Open {
                kind: 3,
                local_port: 0,
                local_addr: [0; 4],
                oflags: 0,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            };
            let (st, _) = net
                .call_with(&req, &[theirs], t(3000))
                .map_err(|_| msg_at(line!()))?;
            ensure_eq!(st, 0, "a stream endpoint opened");
            Ok(mine)
        };
        // calls Connect with `h` and returns what the stack answered at once: Ok(()) the connect started, Err(status) it was refused (SKT1: a call)
        let try_connect = |mine: u64, h: u64| -> Result<Result<(), i32>, Detail> {
            let msg = proto::net::encode_connect([10, 0, 2, 15], 7102, 0, 0)
                .map_err(|_| msg_at(line!()))?;
            let mut rep = [0u8; 64];
            let (n, _) = rt::rpc::call(mine, &msg, &[h], &mut rep, &mut [], t(10_000))
                .map_err(|_| msg_at(line!()))?;
            let Some((status, _)) = proto::net::decode_ep_reply(&rep[..n]) else {
                return Err(msg_at(line!()));
            };
            Ok(if status == 0 { Ok(()) } else { Err(status) })
        };
        let bad = proto::net::status::BAD_HANDLE;
        // a channel
        let chan = sys::channel_create();
        ensure_eq!(chan.status, 0, "a channel to pass by mistake");
        let e1 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e1, chan.a2 as u64)?,
            Err(bad),
            "a channel instead of a socket"
        );
        // one socket used twice
        let pr = sys::socket_create();
        ensure_eq!(pr.status, 0, "a socket pair");
        let (pa, pb) = (pr.a1 as u64, pr.a2 as u64);
        let dup = sys::handle_duplicate(pa, 1 << 31);
        ensure_eq!(dup.status, 0, "a duplicate of the same socket");
        let e2 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e2, pa)?,
            Ok(()),
            "the first use of a socket is fine"
        );
        // (and the connection is made: the bit on the client's end, which `pb` is)
        let up = sys::object_wait(
            pb,
            proto::net::bits::CONNECTED | proto::net::bits::CONNECT_FAILED,
            t(10_000),
        );
        ensure_eq!(up.status, 0, "an outcome");
        ensure!(up.a1 as u32 & proto::net::bits::CONNECTED != 0, "connected");
        let e3 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e3, dup.a1 as u64)?,
            Err(bad),
            "the same socket again"
        );
        // the peer of a socket the stack holds
        let e4 = open_raw(&mut client)?;
        ensure_eq!(try_connect(e4, pb)?, Err(bad), "both ends of one pair");
        for h in [e1, e2, e3, e4] {
            sys::handle_close(h);
        }
        Ok(())
    })();
    f.close();
    r
}

/// OQ5 (S9-SPEC 8.3, OD464): the stack refuses a socket pair made to carry rights (`BadHandle`, the handle closed), so it never meets a rights record; a plain pair
/// is still served.
pub fn netd_refuses_a_socket_pair_that_carries_rights() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let server = f.connect(b"net")?;
        let mut client = f.connect(b"net")?;
        let _l = server
            .listen_stream(7104, 2, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let open_raw = |net: &mut rt::net::Net| -> Result<u64, Detail> {
            let c = sys::channel_create();
            ensure_eq!(c.status, 0, "an endpoint channel");
            let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
            let req = proto::net::Request::Open {
                kind: 3,
                local_port: 0,
                local_addr: [0; 4],
                oflags: 0,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            };
            let (st, _) = net
                .call_with(&req, &[theirs], t(3000))
                .map_err(|_| msg_at(line!()))?;
            ensure_eq!(st, 0, "a stream endpoint opened");
            Ok(mine)
        };
        let try_connect = |mine: u64, h: u64| -> Result<Result<(), i32>, Detail> {
            let msg = proto::net::encode_connect([10, 0, 2, 15], 7104, 0, 0)
                .map_err(|_| msg_at(line!()))?;
            let mut rep = [0u8; 64];
            let (n, _) = rt::rpc::call(mine, &msg, &[h], &mut rep, &mut [], t(10_000))
                .map_err(|_| msg_at(line!()))?;
            let Some((status, _)) = proto::net::decode_ep_reply(&rep[..n]) else {
                return Err(msg_at(line!()));
            };
            Ok(if status == 0 { Ok(()) } else { Err(status) })
        };
        let bad = proto::net::status::BAD_HANDLE;
        // a pair made to carry rights: refused, and the stack's end of it is closed (its peer reads PEER_CLOSED)
        let pr = sys::socket_create_flags(0, rt::abi::socket_create_flags::RIGHTS);
        ensure_eq!(pr.status, 0, "a pair made to carry rights");
        let (ra, rb) = (pr.a1 as u64, pr.a2 as u64);
        let e1 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e1, ra)?,
            Err(bad),
            "a socket pair made to carry rights"
        );
        let w = sys::object_wait(rb, sig::PEER_CLOSED, t(3000));
        ensure_eq!(w.status, 0, "the stack closed the handle it refused");
        ensure!(
            w.a1 as u32 & sig::PEER_CLOSED != 0,
            "the peer end saw PEER_CLOSED"
        );
        // the other end of such a pair is refused as well
        let pr2 = sys::socket_create_flags(0, rt::abi::socket_create_flags::RIGHTS);
        ensure_eq!(pr2.status, 0, "another pair made to carry rights");
        let e2 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e2, pr2.a2 as u64)?,
            Err(bad),
            "either end of a rights pair"
        );
        let w2 = sys::object_wait(pr2.a1 as u64, sig::PEER_CLOSED, t(3000));
        ensure_eq!(
            w2.status,
            0,
            "the stack closed the other end it refused too"
        );
        // a plain pair is served as before
        let plain = sys::socket_create();
        ensure_eq!(plain.status, 0, "a plain pair");
        let e3 = open_raw(&mut client)?;
        ensure_eq!(
            try_connect(e3, plain.a1 as u64)?,
            Ok(()),
            "a plain pair is served"
        );
        let up = sys::object_wait(
            plain.a2 as u64,
            proto::net::bits::CONNECTED | proto::net::bits::CONNECT_FAILED,
            t(10_000),
        );
        ensure_eq!(up.status, 0, "an outcome");
        ensure!(up.a1 as u32 & proto::net::bits::CONNECTED != 0, "connected");
        for h in [e1, e2, e3, rb, pr2.a1 as u64, plain.a2 as u64] {
            sys::handle_close(h);
        }
        Ok(())
    })();
    f.close();
    r
}

/// NLIM2: netd's budget is Linux's from the machine, and a default stream's buffers are Linux's autotuned ones: 16 MiB over loopback
/// with default buffers turns window scaling on, grows the receive buffer past 64 KiB (a grant, counted), arrives byte for byte, and gives
/// every byte of the pool back.
pub fn net_stream_buffers_grow_and_come_back() -> Outcome {
    use proto::net::netd_stat::{POOL_BYTES, POOL_USED, RCV_BUF_LARGEST};
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        // (a) the pool is min(RAM * 3/32, three quarters of the job's room * 3/4), from the test's own readings
        let machine = sys::machine().map_err(|_| msg_at(line!()))?;
        let ram = machine.ram_pages * 4096;
        let root = root_job()?;
        let room = sys::job_usage(root, sys::Reading::PagesInForce);
        sys::handle_close(root);
        ensure_eq!(room.status, 0, "the root job's room");
        let by_room = proto::net::Budget::room_of_pages(room.a2 as u64) / 4 * 3;
        let pool = netd_counter(&mut cfg, POOL_BYTES)?;
        ensure!(
            pool <= ram / 32 * 3 + 4096,
            "the pool is at most 3/32 of RAM: {pool}"
        );
        if by_room >= ram / 32 * 3 * 2 {
            ensure_eq!(
                pool,
                ram * 3 / 32,
                "with room to spare the pool is Linux's tcp_mem[2]"
            );
        }
        let used0 = netd_counter(&mut cfg, POOL_USED)?;
        // (b) 16 MiB through the stack with default buffers
        let (c, s, l) = pair(&mut net, 7400)?;
        let total = 16 * 1024 * 1024usize;
        let (mut sent, mut got) = (0usize, 0usize);
        let mut chunk = [0u8; 16384];
        let mut rbuf = [0u8; 16384];
        let until = sys::clock_get() + 240_000;
        while got < total {
            ensure!(
                sys::clock_get() < until,
                "16 MiB moved in four minutes ({sent} sent, {got} received)"
            );
            if sent < total {
                let n = (total - sent).min(chunk.len());
                for (k, b) in chunk[..n].iter_mut().enumerate() {
                    *b = pattern(13, sent + k);
                }
                if let Ok(w) = c.write(&chunk[..n], sys::clock_get()) {
                    sent += w;
                }
            }
            if let Ok(n) = s.read(&mut rbuf, sys::clock_get()) {
                for (k, &b) in rbuf[..n].iter().enumerate() {
                    if b != pattern(13, got + k) {
                        return Err(msg_at(line!()));
                    }
                }
                got += n;
            } else {
                nap(1)?;
            }
        }
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            counter(&stats, "tcp_wscale_on") >= 1,
            "window scaling was negotiated"
        );
        ensure!(
            counter(&stats, "tcp_rcvbuf_grown") >= 1,
            "the receive buffer was granted growth"
        );
        let largest = netd_counter(&mut cfg, RCV_BUF_LARGEST)?;
        ensure!(largest > 65_535, "a receive buffer past 64 KiB: {largest}");
        // (c) everything comes back
        drop((c, s, l));
        ensure_eq!(
            pool_used_settles(&mut cfg, used0, 20_000)?,
            used0,
            "the pool is what it was before the connection, grown buffers included"
        );
        Ok(())
    })();
    f.close();
    r
}

/// Kill the stack under live streams: each client sees a reset, never end-of-file; the stack comes back and streams work again.
pub fn net_streams_survive_a_stack_restart() -> Outcome {
    let Some(mut f) = start_full_small(SMALL_NETD_PAGES)? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, mut s, _l) = pair(&mut net, 7200)?;
        c.write_all(b"before", t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut six = [0u8; 6];
        read_exact(&mut s, &mut six, t(3000)).map_err(|_| msg_at(line!()))?;
        let pool0 = netd_counter(&mut cfg, proto::net::netd_stat::POOL_BYTES)?;
        ensure!(sup_restart(&f, 1), "netsup answers the restart");
        let mut one = [0u8; 8];
        ensure_eq!(
            s.read(&mut one, t(5000)).err(),
            Some(Stack(proto::net::status::CONN_RESET)),
            "the server end sees a reset when the stack dies, not end-of-file"
        );
        ensure_eq!(
            c.read(&mut one, t(5000)).err(),
            Some(Stack(proto::net::status::CONN_RESET)),
            "and so does the client end"
        );
        drop((c, s));
        // the stack is back: a new connection works (the address came back from the blob)
        let mut net2 = f.connect(b"net")?;
        let mut cfg2 = f.connect(b"net-config")?;
        ensure_eq!(
            netd_counter(&mut cfg2, proto::net::netd_stat::POOL_BYTES)?,
            pool0,
            "the restarted stack reads the same budget (its job is a fresh one, not the dead stack's with its pages still in it)"
        );
        let (c, mut s, _l2) = pair(&mut net2, 7201)?;
        c.write_all(b"after", t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut five = [0u8; 5];
        read_exact(&mut s, &mut five, t(3000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(&five, b"after", "streams work after the restart");
        Ok(())
    })();
    f.close();
    r
}

/// S9 step 4c: the host's own TCP (through `hostfwd=tcp`) as the independent client of a guest listener. The guest echoes until
/// the host's end of stream, then ends its own side; the harness checks 200,000 bytes came back byte for byte and cleanly.
pub fn net_tcp_echo_for_the_host() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(7778, 2, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        sys::debug_write(b"s9: tcpecho ready\n");
        let Ok(s) = l.accept(t(40_000)) else {
            sys::debug_write(
                b"s9: no host TCP client came (the harness did not start one): skipped\n",
            );
            return Ok(());
        };
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        loop {
            match s.read(&mut buf, t(30_000)) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    s.write_all(&buf[..n], t(30_000))
                        .map_err(|_| msg_at(line!()))?;
                }
                Err(_) => return Err(msg_at(line!())),
            }
        }
        s.shutdown_write();
        ensure_eq!(total, 200_000, "the host's 200,000 bytes were echoed");
        nap(drain_ms(300))?;
        Ok(())
    })();
    f.close();
    r
}

/// How long a test lets the last bytes and the close drain after its final write before it stops the stack: a short time on the
/// clean link, long enough for a few retransmission timeouts when the harness runs the guest behind the lossy relay (Q30).
fn drain_ms(clean: u64) -> u64 {
    if sys::debug_stat(9) != 0 {
        12_000
    } else {
        clean
    }
}

/// The host port of one of the harness's fixtures for this boot (`debug_stat` 15, T195: `which` 0 the TCP server, 1 the DNS server, 2 the
/// HTTP server, 3 a port the harness holds bound but not listening, where a connection is refused). The harness binds them where the host has room and says where on the kernel line, so two boots on one host do not
/// collide. `None`: this boot has no harness fixtures, and the tests that need them skip, saying so.
fn host_fixture(which: u32) -> Option<u16> {
    kcore::testlog::host_port(sys::debug_stat(15), which)
}

/// The other direction: the guest connects to a TCP server on the host (10.0.2.2 through slirp), reads a greeting and 300,000
/// bytes, sends 100,000 bytes back and shuts its side down. The harness checks what the server received.
pub fn net_tcp_to_the_host_server() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let Some(port) = host_fixture(0) else {
            sys::debug_write(b"s9: no host TCP server (the kernel line names none): skipped\n");
            return Ok(());
        };
        let mut s = match net.connect_stream([10, 0, 2, 2], port, 0, 0, 0, t(8000)) {
            Ok(s) => s,
            Err(Stack(10)) | Err(NetError::TimedOut) => {
                sys::debug_write(
                    b"s9: no host TCP server on its port (the harness did not start one): skipped\n",
                );
                return Ok(());
            }
            Err(_) => return Err(msg_at(line!())),
        };
        let mut greeting = [0u8; 16];
        read_exact(&mut s, &mut greeting, t(10_000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(&greeting, b"HELLO-FROM-HOST\n", "the server's greeting");
        let mut got = 0usize;
        let mut buf = [0u8; 8192];
        while got < 300_000 {
            let n = s.read(&mut buf, t(30_000)).map_err(|_| msg_at(line!()))?;
            ensure!(n > 0, "the stream did not end early");
            for (k, &b) in buf[..n].iter().enumerate() {
                if b != pattern(3, got + k) {
                    return Err(msg_at(line!()));
                }
            }
            got += n;
        }
        ensure_eq!(
            s.read(&mut buf, t(30_000)).map_err(|_| msg_at(line!()))?,
            0,
            "a clean end of stream after the 300,000 bytes"
        );
        let out: Vec<u8> = (0..100_000usize).map(|i| pattern(4, i)).collect();
        if let Err(e) = s.write_all(&out, t(30_000)) {
            let mut d = Detail::new();
            let _ = core::fmt::Write::write_fmt(
                &mut d,
                format_args!("writing to the host server: {e:?}"),
            );
            return Err(d);
        }
        s.shutdown_write();
        nap(drain_ms(500))?;
        sys::debug_write(b"s9: host-tcp-server done\n");
        Ok(())
    })();
    f.close();
    r
}

/// A connect that waits out a full pool: a connection the client just closed keeps its charge until its orphan has drained (up to
/// 20 s, N22), so a churning client may see NoBuffers or Quota for a moment. Anything else is an error.
fn connect_patiently(net: &mut rt::net::Net, port: u16) -> Result<rt::net::Stream, Detail> {
    for _ in 0..400 {
        match net.connect_stream([10, 0, 2, 15], port, 0, 4096, 4096, sys::clock_get() + 8000) {
            Ok(s) => return Ok(s),
            Err(Stack(6)) | Err(Stack(8)) => nap(50)?,
            Err(e) => {
                let mut d = Detail::new();
                let _ = core::fmt::Write::write_fmt(&mut d, format_args!("connect: {e:?}"));
                return Err(d);
            }
        }
    }
    Err(msg_at(line!()))
}

/// Churn (Q32, tier 1 in a short form, the full 2,000 connections with `bench=full`): connections opened and closed in every way,
/// in sequence over one listener and then 32 at a time over two, with nothing left behind. The leak check is by capacity: after the
/// churn the client account takes exactly its full complement of streams again (the account arithmetic is exact, so a leaked
/// reservation anywhere shows as a Quota too early), and a closed connection's port can be listened on afresh.
pub fn net_tcp_churn() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let full = sys::debug_stat(7) != 0;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut sa = f.connect(b"net")?;
        let mut sb = f.connect(b"net")?;
        let mut sc = f.connect(b"net")?;
        let mut sd = f.connect(b"net")?;
        let mut client = f.connect(b"net")?;
        // (an account holds at most 32 connections, its service connection among them: 32 streams at once need two clients)
        let mut client2 = f.connect(b"net")?;
        let t0 = sys::clock_get();
        let pool_base = netd_counter(&mut cfg, proto::net::netd_stat::POOL_USED)?;
        // (SKT9: the stack's counters before the churn, for the figures printed at its end)
        let stats0 = cfg.stats(t(5000)).map_err(|_| msg_at(line!()))?;
        // ---- in sequence: one listener, N connections, four ways to end
        let n_seq = if full { 2000 } else { 100 };
        let l = sa
            .listen_stream(7200, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        for i in 0..n_seq {
            let mut c = connect_patiently(&mut client, 7200)?;
            let mut s = l.accept(t(8000)).map_err(|_| msg_at(line!()))?;
            let msg = [pattern(11, i), pattern(12, i), 7, 8];
            c.write_all(&msg, t(5000)).map_err(|_| msg_at(line!()))?;
            let mut got = [0u8; 4];
            read_exact(&mut s, &mut got, t(5000)).map_err(|_| msg_at(line!()))?;
            ensure_eq!(got, msg, "connection {i}: the bytes arrived");
            match i % 4 {
                0 => drop((c, s)),
                1 => {
                    drop(s);
                    drop(c);
                }
                2 => {
                    c.abort().map_err(|_| msg_at(line!()))?;
                    drop((c, s));
                }
                _ => {
                    s.write_all(&got, t(5000)).map_err(|_| msg_at(line!()))?;
                    drop(s);
                    let mut back = [0u8; 4];
                    read_exact(&mut c, &mut back, t(5000)).map_err(|_| msg_at(line!()))?;
                    drop(c);
                }
            }
        }
        drop(l);
        // ---- 32 at a time over four listeners (eight posted accepts each), rounds of connect, exchange and a mixed close
        let rounds = if full { 40 } else { 3 };
        // (four server accounts with eight posted accepts each: an accepted stream holds 32 KiB, so a account with sixteen of
        // them has no room for the next round's SYNs until its streams have drained)
        let mut ls = Vec::new();
        for (i, srv) in [&mut sa, &mut sb, &mut sc, &mut sd].into_iter().enumerate() {
            ls.push(
                srv.listen_stream(7201 + i as u16, 8, 0, t(3000))
                    .map_err(|_| msg_at(line!()))?,
            );
        }
        for round in 0..rounds {
            let mut clients = Vec::new();
            for k in 0..32usize {
                let port = 7201 + (k % 4) as u16;
                let who = if k < 16 { &mut client } else { &mut client2 };
                let c = connect_patiently(who, port)?;
                clients.push(c);
            }
            let mut servers = Vec::new();
            for k in 0..32usize {
                servers.push(ls[k % 4].accept(t(8000)).map_err(|_| msg_at(line!()))?);
            }
            // (accepts come in arrival order per listener, which is the order of the connects)
            for (k, c) in clients.iter_mut().enumerate() {
                c.write_all(&[k as u8; 100], t(5000))
                    .map_err(|_| msg_at(line!()))?;
            }
            let mut buf = [0u8; 100];
            for (k, s) in servers.iter_mut().enumerate() {
                read_exact(s, &mut buf, t(5000)).map_err(|_| msg_at(line!()))?;
                ensure!(
                    buf.iter().all(|&b| b == k as u8),
                    "round {round} stream {k}: the right bytes on the right connection"
                );
            }
            for (k, (c, s)) in clients.into_iter().zip(servers).enumerate() {
                match k % 4 {
                    0 => drop(c),
                    1 => drop(s),
                    2 => {
                        let c = c;
                        c.abort().map_err(|_| msg_at(line!()))?;
                    }
                    _ => {}
                }
            }
        }
        drop(ls);
        // ---- nothing left behind: the account takes streams again (eight, the listener's backlog), once the
        // orphans and the closing connections have gone (a bounded time: 20 s for an orphan, TIME-WAIT is not charged)
        let l = sa
            .listen_stream(7210, 8, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut settled = false;
        for _ in 0..60 {
            let mut held = Vec::new();
            let mut ok = true;
            for _ in 0..8 {
                match client.connect_stream([10, 0, 2, 15], 7210, 0, 4096, 4096, t(5000)) {
                    Ok(s) => held.push(s),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            drop(held);
            for _ in 0..8 {
                let _ = l.accept(t(200));
            }
            if ok {
                settled = true;
                break;
            }
            nap(500)?;
        }
        ensure!(settled, "the account's streams came back after the churn");
        drop(l);
        ensure_eq!(
            pool_used_settles(&mut cfg, pool_base, 40_000)?,
            pool_base,
            "the pool is exactly what it was before the churn"
        );
        let secs = (sys::clock_get() - t0) / 1000;
        let msg = alloc::format!(
            "s9: churn done ({n_seq} in sequence, {rounds} rounds of 32) in {secs} s\n"
        );
        sys::debug_write(msg.as_bytes());
        // the stack's counters over the churn: every counter that moved, as `id:delta` (the stack's own are 1000 and up: WAKES 1000; the ring's
        // frames and doorbells follow the core's counters)
        if let Ok(stats1) = cfg.stats(t(5000)) {
            let mut line = alloc::string::String::from("s9: churn counters:");
            for (id, v) in stats1.iter().map(|s| (s.0, s.1)) {
                let before = stats0.iter().find(|s| s.0 == id).map_or(0, |s| s.1);
                if v != before {
                    line.push_str(&alloc::format!(" {id}:{}", v.wrapping_sub(before)));
                }
            }
            line.push('\n');
            sys::debug_write(line.as_bytes());
        }
        Ok(())
    })();
    f.close();
    r
}

/// The random service (S9 step 5): bytes from a generator seeded by the entropy device, never the same twice, with the
/// balance of a good source; and refusal rather than invention when there is no device.
pub fn random_service_gives_seeded_distinct_bytes() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut v = f.view(b"random")?;
        let mut r = rt::random::Random::connect(&mut v).map_err(|_| msg_at(line!()))?;
        let mut a = [0u8; 4096];
        let mut b = [0u8; 4096];
        // (NR13: a read that does not wait answers at once, bytes or `Seeding`, and never `NotSeeded` while the device is there; the read that waits for the seed has no
        // deadline of its own to pass: it is answered when the seed comes, or `NotSeeded` when it never can)
        match r.fill_nowait(&mut a[..16], t(8000)) {
            Ok(()) | Err(rt::random::RandomError::Seeding) => {}
            Err(rt::random::RandomError::NotSeeded) => {}
            Err(_) => return Err(msg_at(line!())),
        }
        // (the first call: the registry holds the open until the service has published, so this deadline covers that wait)
        match r.fill(&mut a, u64::MAX) {
            Ok(()) => {}
            Err(rt::random::RandomError::NotSeeded) => {
                sys::debug_write(
                    b"s9: no entropy device: the random service refuses, as it should\n",
                );
                return Ok(());
            }
            Err(_) => return Err(msg_at(line!())),
        }
        r.fill(&mut b, t(5000)).map_err(|_| msg_at(line!()))?;
        ensure!(a != b, "two reads differ");
        ensure!(a.iter().any(|&x| x != a[0]), "not constant");
        let ones: u32 = a.iter().chain(b.iter()).map(|x| x.count_ones()).sum();
        ensure!(
            (ones as i64 - 4 * 8192).abs() < 1000,
            "bit balance of 8 KiB: {ones} ones in 65536 bits"
        );
        let mut counts = [0u32; 256];
        for &x in a.iter().chain(b.iter()) {
            counts[x as usize] += 1;
        }
        ensure!(counts.iter().all(|&c| c < 80), "no byte value dominates");
        // a long request is served in pieces; a zero-length one is refused by the protocol, not answered with nothing
        let mut big = [0u8; 10_000];
        r.fill(&mut big, t(5000)).map_err(|_| msg_at(line!()))?;
        ensure!(big.iter().any(|&x| x != 0), "a long read is filled");
        sys::debug_write(b"s9: random service ok\n");
        Ok(())
    })();
    f.close();
    r
}

/// IOMMU11: `rngd` seeds the random service from virtio-rng-pci (00:04.0) behind the IOMMU. It claims the function for a job of its
/// own, the one it runs in (its connection to the manager is bound to that job; a claim naming a job is refused), which pays for the
/// two pages of queue memory and data, holds the domain's mappings and its one vector, and carries the manager's finite limits; the service serves seeded bytes; when `rngd` dies the claim goes with its connection, and the mappings with the
/// domain. Needs no network device (a Kernel test: shard k, the entropy boot).
pub fn rng_seeds_through_the_iommu() -> Outcome {
    const RNG_RID: u16 = 0x20;
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let bi = boot_image_vmo()?;
    let root_j = root_job()?;
    let mj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    let sj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    let rj = job(root_j, u64::MAX, u64::MAX, u64::MAX)?;
    sys::handle_close(root_j);
    let (mgr, mine, spare) = start_mgr(res, bi, mj)?;
    sys::handle_close(spare);
    let mut procs = vec![mgr];
    let mut reg_ch = 0;
    let mut gj_ch = 0;
    let r = (|| -> Outcome {
        let (off, len) = image_entry(bi, b"bin/registryd")?;
        let image = rt::spawn::ImageRef {
            vmo: bi,
            offset: off,
            len,
        };
        let (reg_mine, reg_theirs) = channel()?;
        reg_ch = reg_mine;
        let s = Startup::with(&[b"registryd"], &[], &[], &[(Role::ServiceRegistry, 0)]).unwrap();
        let reg = image
            .spawn_in(
                &s.encode_inline().map_err(|_| msg_at(line!()))?,
                &[reg_theirs],
                rj,
            )
            .map_err(|_| msg_at(line!()))?;
        procs.push(reg);
        let mut root = Fs::new(reg_mine);
        let rng_pub = root.clone_conn(prt::ALL).map_err(|e| msg_e(e, line!()))?;
        // ClaimRng is only for a connection bound to the driver's job, and names no job: on our unbound connection it is refused
        // with no handle and with a job of the claimant's choosing (which is how a driver would name a side job to escape the limits)
        let req = proto::devmgr::encode_claim_rng(3, 0).unwrap();
        sys::channel_write(mine, req.as_ptr(), req.len(), core::ptr::null(), 0);
        ensure_eq!(
            devmgr_status(mine, 3)?,
            proto::devmgr::Status::BadRequest,
            "ClaimRng on a connection bound to no job"
        );
        // and on a bound connection a claim that names a job, of either kind, is refused too
        let (scratch, bound) = rngd_job_and_conn(sj, mine, 4)?;
        let refused = (|| -> Outcome {
            for (txid, req) in [
                (1u32, proto::devmgr::encode_claim_rng(1, 0).unwrap()),
                (2, proto::devmgr::encode_claim_pci(2, RNG_RID).unwrap()),
            ] {
                let side = job(sj, u64::MAX, u64::MAX, u64::MAX)?;
                if sys::channel_write(bound, req.as_ptr(), req.len(), &side, 1).status != 0 {
                    sys::handle_close(side);
                    return Err(msg_at(line!()));
                }
                ensure_eq!(
                    devmgr_status(bound, txid)?,
                    proto::devmgr::Status::BadRequest,
                    "a claim naming a job on a bound connection"
                );
            }
            Ok(())
        })();
        sys::handle_close(bound);
        sys::handle_close(scratch);
        refused?;
        // Connect with three handles, or with a second that is not a job, is refused
        for (txid, with_job) in [(5u32, true), (6, false)] {
            let (a, b) = channel()?;
            let mut hs = vec![b];
            if with_job {
                hs.push(job(sj, u64::MAX, u64::MAX, u64::MAX)?);
            }
            hs.push(ok(sys::event_create(), "an event")?.a1 as u64);
            let status = connect_with(mine, txid, &hs)?;
            sys::handle_close(a);
            ensure_eq!(
                status,
                proto::devmgr::Status::BadRequest,
                "Connect with {} handles",
                hs.len()
            );
        }
        let (gj, rng_dm) = rngd_job_and_conn(sj, mine, 9)?;
        gj_ch = gj;
        let rng = spawn_prog(
            bi,
            b"bin/rngd",
            &[b"rngd"],
            vec![(Role::ServiceDevmgr, 0), (Role::ServiceRegistry, 1)],
            &[rng_dm, rng_pub.ch],
            gj,
        )?;
        procs.push(rng);
        let t = |n: u64| sys::clock_get() + n;
        let mut v = root
            .view(&[b"random"], prt::READ | prt::ENUMERATE)
            .map_err(|e| msg_e(e, line!()))?;
        let mut rs = rt::random::Random::connect(&mut v).map_err(|_| msg_at(line!()))?;
        let mut a = [0u8; 256];
        // (a read that does not wait: bytes if the seed has come, `Seeding` if not yet, never `NotSeeded` with the device claimed)
        match rs.fill_nowait(&mut a[..16], t(8000)) {
            Ok(()) | Err(rt::random::RandomError::Seeding) => {}
            Err(_) => return Err(msg_at(line!())),
        }
        // (and one that waits for the seed, which comes as an event of the service's port: no deadline of its own)
        match rs.fill(&mut a, u64::MAX) {
            Ok(()) => {}
            Err(rt::random::RandomError::NotSeeded) => {
                return Err(msg_at(line!()));
            }
            Err(_) => return Err(msg_at(line!())),
        }
        ensure!(
            a.iter().any(|&x| x != a[0]),
            "seeded bytes are not constant"
        );
        // the function is claimed, and the claim is the job's: its domain's two pages of mappings and its one vector
        let e = pci_list(mine, 7)?;
        let f = e
            .iter()
            .find(|e| e.rid == RNG_RID)
            .ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(
            (
                f.vendor,
                f.device,
                f.flags & proto::devmgr::PCI_CLAIMED != 0
            ),
            (0x1af4, 0x1044, true),
            "virtio-rng-pci at 00:04.0, claimed"
        );
        // the driver runs in the job the claim limits and charges (IOMMU-SPEC 9 step 2): that job holds rngd, the domain's two
        // mapped pages, its one vector and the two DMA pages, under finite limits the manager set
        ensure_eq!(
            (
                job_use(gj, R::Processes)?.0,
                job_use(gj, R::IoPages)?.0,
                job_use(gj, R::IoVectors)?.0
            ),
            (1, 2, 1),
            "rngd's own job holds rngd, the domain's two mapped pages and its one vector"
        );
        let (io_limit, vec_limit) = (job_use(gj, R::IoPages)?.1, job_use(gj, R::IoVectors)?.1);
        // (the limits are effective ones, the smallest along the ancestors: neither `sj` nor the root has any, so these are the ones
        // the manager set on rngd's own job)
        ensure_eq!(
            (job_use(sj, R::IoPages)?.1, job_use(sj, R::IoVectors)?.1),
            (u64::MAX, u64::MAX),
            "no I/O limits above rngd's job"
        );
        ensure!(
            io_limit >= 2 && io_limit != u64::MAX && vec_limit == 1,
            "the manager set finite limits on rngd's job ({io_limit} I/O pages, {vec_limit} vectors)"
        );
        ensure!(
            job_use(mj, R::IoPages)?.0 == 0,
            "the manager's job holds no I/O-mapped page"
        );
        // its death drops the claim with its connection, and the mappings with the domain
        sys::process_kill(rng, -1);
        wait_ended(rng, 3000)?;
        let until = sys::clock_get() + 3000;
        loop {
            let e = pci_list(mine, 8)?;
            let f = e
                .iter()
                .find(|e| e.rid == RNG_RID)
                .ok_or_else(|| msg_at(line!()))?;
            if f.flags & proto::devmgr::PCI_CLAIMED == 0 {
                break;
            }
            ensure!(
                sys::clock_get() < until,
                "the function stayed claimed after rngd died"
            );
            rt::io::nap(5);
        }
        // (T308: rngd's own credits were done at its TERMINATED; the domain and its DMA pages are the manager's to give back, in its own time,
        // which has no kernel event)
        usage_settles(gj, R::IoPages, 0, 3000)?;
        usage_settles(gj, R::IoVectors, 0, 3000)?;
        usage_settles(gj, R::Pages, 0, 3000)?;
        sys::debug_write(b"entropy: rngd seeded from the PCI device through the IOMMU\n");
        Ok(())
    })();
    for &p in &procs {
        sys::process_kill(p, -1);
        let _ = sys::object_wait(p, sig::TERMINATED, sys::clock_get() + 3000);
        sys::handle_close(p);
    }
    for h in [mine, reg_ch, gj_ch, res] {
        sys::handle_close(h);
    }
    let settled = [mj, sj, rj].map(|j| job_settled(j, R::Pages, 0));
    for j in [mj, sj, rj] {
        sys::handle_close(j);
    }
    r?;
    settled.into_iter().collect()
}

/// Run `ctest <mode>` (`mode` is one word, or words separated by a space; `libc/tests/c/transcript.c` dispatches on the first) against the stack `f` started: its output (`FAIL` lines fail it, and so does a
/// nonzero exit) is returned for the caller's own checks.
fn run_ctest_over_the_stack(f: &mut Full, mode: &[u8]) -> Result<Vec<u8>, Detail> {
    let bi = boot_image_vmo()?;
    let (off, len) = image_entry(bi, b"bin/ctest")?;
    let image = rt::spawn::ImageRef {
        vmo: bi,
        offset: off,
        len,
    };
    let (out_mine, out_theirs) = socket()?;
    let svc_view = f.view(b"net")?;
    let s = crate::startup_of_vecs(
        core::iter::once(b"ctest".to_vec())
            .chain(mode.split(|&b| b == b' ').map(<[u8]>::to_vec))
            .collect(),
        // (the harness's scripted DNS server, when this boot has one: T195; without it `getaddrinfo` asks the configured server and the
        // test takes its EAI_AGAIN branch)
        host_fixture(1)
            .map(|p| alloc::format!("RESOLVER=10.0.2.2:{p}").into_bytes())
            .into_iter()
            .collect(),
        vec![(b"/svc".to_vec(), 1)],
        vec![(Role::Descriptors, 0)],
    );
    let bytes = s.encode_inline().map_err(|_| msg_at(line!()))?;
    let p = image
        .spawn(
            &bytes,
            &[crate::stdio_bundle(None, out_theirs)?, svc_view.ch],
        )
        .map_err(|e| {
            let mut d = Detail::new();
            let _ = core::fmt::Write::write_fmt(&mut d, format_args!("spawn ctest: {e:?}"));
            d
        })?;
    let mut got = Vec::new();
    let mut buf = [0u8; 2048];
    let limit = sys::clock_get() + 40_000;
    let mut timed_out = false;
    loop {
        if sys::clock_get() >= limit {
            timed_out = true;
            sys::process_kill(p, -1);
            break;
        }
        let w = sys::object_wait(
            out_mine,
            sig::READABLE | sig::PEER_CLOSED,
            sys::clock_get() + 500,
        );
        if w.status != 0 {
            continue;
        }
        match rt::io::read(out_mine, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    }
    wait_ended(p, 5000)?;
    let code = if timed_out {
        -9999
    } else {
        sys::process_exit_code(p).a1 as i64
    };
    sys::handle_close(p);
    sys::handle_close(out_mine);
    ensure!(
        code != 99,
        "ctest is a stub: the build had no RISC-V C compiler (set CC_RISCV)"
    );
    let mut failed = 0;
    for line in got.split(|&b| b == b'\n') {
        if line.starts_with(b"FAIL") {
            failed += 1;
        }
        if code != 0 || line.starts_with(b"FAIL") || line.starts_with(b"sockets:") {
            let mut l = b"s9: c|".to_vec();
            l.extend_from_slice(&line[..line.len().min(300)]);
            sys::debug_write(&l);
        }
    }
    ensure_eq!(failed, 0, "no C socket check failed");
    ensure_eq!(code, 0, "ctest exits 0");
    Ok(got)
}

/// S9 step 6, Q28: a C program using BSD sockets (`ctest sockets`, `libc/tests/c/sockets.c`) over loopback and the stack:
/// refusals with the right errno, TCP echo of 100,000 bytes through nonblocking calls and `poll`, `select`, a connect in
/// progress and its `SO_ERROR`, a reset by `SO_LINGER {1,0}`, UDP, and `SO_RCVTIMEO`. Its output goes to the serial log; the
/// test fails if any line says FAIL or the exit code is not 0.
pub fn c_sockets_over_the_stack() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        // wait until the stack serves `net`
        let _warm = f.connect(b"net")?;
        let got = run_ctest_over_the_stack(&mut f, b"sockets")?;
        ensure!(got.windows(8).any(|w| w == b"ok: bind"), "the checks ran");
        // LSC4: the threaded part prints what the host's build of it prints
        let want: &[u8] = include_bytes!("../../libc/tests/c/sockets_threads.expected");
        ensure!(
            got.windows(want.len()).any(|w| w == want),
            "the threaded socket checks print the host's transcript"
        );
        Ok(())
    })();
    f.close();
    r
}

/// EPL1: `ctest epoll` (`libc/tests/c/epoll.c`), epoll over pipes, socketpairs, TCP and UDP over loopback, its timer and a signal,
/// prints what the host's build of it prints (`epoll.expected`) and exits 0.
pub fn net_epoll_is_the_hosts_in_a_c_program() -> Outcome {
    const WANT: &[u8] = include_bytes!("../../libc/tests/c/epoll.expected");
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"epl1: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        // (a directory of its own to work in: the program makes a regular file)
        let (_fsd, mut root, _bi) = start_memfsd()?;
        let tmp = root
            .open(b"tmp", pfl::DIRECTORY, RW_DIR)
            .map_err(|e| msg_e(e, line!()))?;
        let (p, out_mine) = spawn_with_svc_in(
            &mut f,
            b"bin/ctest",
            &[b"ctest", b"epoll"],
            vec![],
            Some((b"/tmp", tmp.ch)),
        )?;
        let (code, got) = finish_with_svc(p, out_mine, 40_000)?;
        ensure!(
            code != 99,
            "ctest is a stub: the build had no RISC-V C compiler (set CC_RISCV)"
        );
        if got != WANT || code != 0 {
            for line in got.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                let mut l = b"epl1: c|".to_vec();
                l.extend_from_slice(&line[..line.len().min(200)]);
                sys::debug_write(&l);
            }
        }
        ensure!(
            got == WANT,
            "ctest epoll printed something other than the host (the c| lines)"
        );
        ensure_eq!(code, 0, "ctest epoll exits 0");
        Ok(())
    })();
    f.close();
    r
}

/// SKT5 (NET-SPEC 6.6): a UDP endpoint connected to a peer takes only the peer's datagrams. 600 datagrams from a stranger, sent before one from the peer, never
/// reach it: the peer's is the first it reads, nothing is queued behind it, its `dropped` count is 0 (the strangers were never queued or charged) and the stack
/// counted them (`udp_filtered`). A datagram queued before the connect stays, and a disconnect hears everyone again.
pub fn a_stranger_cannot_fill_a_connected_udp_socket() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        const ME: [u8; 4] = [10, 0, 2, 15];
        let a = net
            .open_udp(7410, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let b = net
            .open_udp(7411, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let c = net
            .open_udp(7412, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        a.connect(Some((ME, 7411))).map_err(|_| msg_at(line!()))?;
        let q = a.query(false).map_err(|_| msg_at(line!()))?;
        ensure_eq!(q.remote, (ME, 7411), "Query says who it is connected to");
        ensure_eq!(q.local.1, 7410, "and what it is bound to");
        // (the loopback queue holds 1000 datagrams: these all get there)
        for _ in 0..600 {
            // (a full channel is waited out: its end is writable again when the stack has read some)
            loop {
                match c.send_to(ME, 7410, b"stranger") {
                    Ok(()) => break,
                    Err(NetError::Sys(s))
                        if s == abi::status::Status::ShouldWait.code()
                            || s == abi::status::Status::Quota.code() =>
                    {
                        ensure_eq!(
                            sys::object_wait(c.channel(), sig::WRITABLE, t(10_000)).status,
                            0,
                            "the stack reads the strangers"
                        );
                    }
                    Err(_) => return Err(msg_at(line!())),
                }
            }
        }
        // (the stack serves each endpoint's channel in its own time: a call on the strangers' channel is answered only after the stack has taken every send
        // before it, and the loopback queue is in order, so the peer's datagram sent now is behind every stranger's)
        c.query(false).map_err(|_| msg_at(line!()))?;
        b.send_to(ME, 7410, b"peer").map_err(|_| msg_at(line!()))?;
        let d = a.recv(t(10_000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            &d.payload[..],
            b"peer",
            "the first datagram it reads is the peer's"
        );
        ensure_eq!(
            (d.port, d.dropped),
            (7411, 0),
            "nothing was dropped for want of room"
        );
        ensure!(
            matches!(a.try_recv(), Err(NetError::WouldBlock)),
            "and nothing is queued behind it"
        );
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            counter(&stats, "udp_filtered") + counter(&stats, "tcp_loopback_dropped"),
            600,
            "the stack counted every stranger's datagram"
        );
        ensure_eq!(
            counter(&stats, "udp_filtered"),
            600,
            "none was lost on the way"
        );
        // a datagram queued before the connect stays; a disconnect hears everyone
        a.connect(None).map_err(|_| msg_at(line!()))?;
        c.send_to(ME, 7410, b"early").map_err(|_| msg_at(line!()))?;
        let d = a.recv(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            &d.payload[..],
            b"early",
            "a disconnected endpoint hears a stranger"
        );
        c.send_to(ME, 7410, b"queued")
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(a.channel(), sig::READABLE, t(5000)).status,
            0,
            "the datagram is queued before the connect"
        );
        a.connect(Some((ME, 7411))).map_err(|_| msg_at(line!()))?;
        let d = a.recv(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            (&d.payload[..], d.port),
            (&b"queued"[..], 7412),
            "a datagram queued before the connect stays"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SKT5 (NET-SPEC 6.5, 7.2, OD442 (3)): a datagram to a closed port is refused with a port unreachable, loopback included; for a connected endpoint it is the
/// endpoint's error. The error bit of its channel goes up, `Query` takes the error once (`CONN_REFUSED`) and lowers the bit, and another holder reads 0.
/// (The errno at the next call is the C library's: `ctest udp`.)
pub fn a_send_to_a_closed_port_is_connection_refused_at_the_next_call() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        const ME: [u8; 4] = [10, 0, 2, 15];
        let a = net.open_udp(0, 0, t(3000)).map_err(|_| msg_at(line!()))?;
        let bit = proto::net::udp_bits::ERROR;
        ensure!(!a.error_pending(), "no error before anything is sent");
        // not connected: the datagram to a closed port draws no error for the endpoint
        a.send_to(ME, 7499, b"x").map_err(|_| msg_at(line!()))?;
        let b = net
            .open_udp(7498, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        b.send_to(
            ME,
            a.query(false).map_err(|_| msg_at(line!()))?.local.1,
            b"marker",
        )
        .map_err(|_| msg_at(line!()))?;
        a.recv(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            !a.error_pending(),
            "an endpoint that is not connected has no error"
        );
        // connected: the refusal is its error
        a.connect(Some((ME, 7499))).map_err(|_| msg_at(line!()))?;
        a.send_to(ME, 7499, b"knock").map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(a.channel(), bit, t(5000)).status,
            0,
            "the error bit comes up (an event, not a poll)"
        );
        let first = a.query(true).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            first.error,
            proto::net::status::CONN_REFUSED,
            "the error is a refusal"
        );
        ensure!(!a.error_pending(), "taking the error lowers the bit");
        let second = a.query(true).map_err(|_| msg_at(line!()))?;
        ensure_eq!(second.error, 0, "it is taken once");
        // a second refusal, left untaken, and a third on top of it: one error, taken once
        a.send_to(ME, 7499, &[7u8; 1000])
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(a.channel(), bit, t(5000)).status,
            0,
            "the bit comes up again"
        );
        let third = a.query(true).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            third.error,
            proto::net::status::CONN_REFUSED,
            "refused again"
        );
        ensure!(
            !a.error_pending(),
            "nothing is left up once the error is taken"
        );
        let stats = cfg.stats(t(3000)).map_err(|_| msg_at(line!()))?;
        ensure!(
            counter(&stats, "icmp_unreachable_sent") >= 3,
            "the stack sent the port unreachables (loopback included)"
        );
        // the datagram of a send is not the endpoint's: a blocked receive is woken by the bit (the wait of the C library)
        let (obj, mask) = a.recv_wait_with_error();
        ensure_eq!(obj, a.channel(), "the wait names the endpoint's channel");
        ensure!(mask & bit != 0, "and the error bit");
        Ok(())
    })();
    f.close();
    r
}

/// SKT5 (NET-SPEC 6.6, 7.2): `ctest udp` (`libc/tests/c/udp.c`): connected UDP over loopback (the peer's datagrams only, connect again, `AF_UNSPEC`, a datagram
/// queued before a connect), `MSG_PEEK`, truncation and `MSG_TRUNC`, `ECONNREFUSED` at the next send or receive, `POLLERR` and `SO_ERROR` read once. It prints what a
/// Linux host prints (`udp.expected`) and exits 0.
pub fn net_udp_is_the_hosts_in_a_c_program() -> Outcome {
    const WANT: &[u8] = include_bytes!("../../libc/tests/c/udp.expected");
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"skt5: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let got = run_ctest_over_the_stack(&mut f, b"udp")?;
        if got != WANT {
            for line in got.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                let mut l = b"skt5: c|".to_vec();
                l.extend_from_slice(&line[..line.len().min(200)]);
                sys::debug_write(&l);
            }
        }
        ensure!(
            got == WANT,
            "ctest udp printed something other than the host (the c| lines)"
        );
        Ok(())
    })();
    f.close();
    r
}

// ---------------------------------------------------------------------------------------------------- SKT3

/// `ctest prefork MODE` (`libc/tests/c/prefork.c`) with the network view as `/svc` and the spawn service the shell gives (every `posix_spawn` starts `ctest` again, with the
/// descriptors the request names, in the program's own job, as `ctest_case_out` does): the program's standard output, which must be the transcript of a Linux host
/// (`prefork_MODE.expected`) and the exit code 0. The program and everything it made end with the job, which is checked empty.
fn prefork_over_the_stack(mode: &str, want: &str) -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"skt3: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let bi = boot_image_vmo()?;
        let (off, len) = image_entry(bi, b"bin/ctest")?;
        let image = rt::spawn::ImageRef {
            vmo: bi,
            offset: off,
            len,
        };
        let root = root_job()?;
        let j = job(root, u64::MAX, u64::MAX, u64::MAX)?;
        let (out_mine, out_theirs) = socket()?;
        let (spawn_mine, spawn_theirs) = channel()?;
        let svc_view = f.view(b"net")?;
        let s = crate::startup_of_vecs(
            vec![
                b"ctest".to_vec(),
                b"prefork".to_vec(),
                mode.as_bytes().to_vec(),
            ],
            vec![],
            vec![(b"/svc".to_vec(), 1)],
            vec![(Role::Descriptors, 0), (Role::ServiceSpawn, 2)],
        );
        let bytes = s.encode_inline().map_err(|_| msg_at(line!()))?;
        let p = image
            .spawn_in(
                &bytes,
                &[
                    crate::stdio_bundle(None, out_theirs)?,
                    svc_view.ch,
                    spawn_theirs,
                ],
                j,
            )
            .map_err(|e| {
                let mut d = Detail::new();
                let _ = core::fmt::Write::write_fmt(&mut d, format_args!("spawn ctest: {e:?}"));
                d
            })?;
        serve_spawns(spawn_mine, image, j, None, &[])?;
        sys::handle_close(spawn_mine);
        if let Err(e) = wait_ended(p, 60_000) {
            sys::process_kill(p, 0);
            let said = read_to_end(out_mine).unwrap_or_default();
            return Err(detail(&alloc::format!(
                "{}; the program had printed {:?}",
                String::from_utf8_lossy(e.as_bytes()),
                String::from_utf8_lossy(&said)
            )));
        }
        let code = sys::process_exit_code(p).a1 as i64;
        sys::handle_close(p);
        let got = read_to_end(out_mine)?;
        sys::handle_close(out_mine);
        let text = String::from_utf8_lossy(&got).into_owned();
        if text != want || code != 0 {
            for line in text.lines() {
                let mut l = b"skt3: c|".to_vec();
                l.extend_from_slice(&line.as_bytes()[..line.len().min(200)]);
                sys::debug_write(&l);
            }
        }
        // (the children, the workers and the programs it started were all ended, or end with their job)
        sys::job_kill(j, 0);
        job_settled(j, R::Processes, 0)?;
        sys::handle_close(j);
        sys::handle_close(root);
        ensure!(
            code != 99,
            "ctest is a stub: the build had no RISC-V C compiler (set CC_RISCV)"
        );
        ensure_eq!(text, want, "ctest prefork printed what the host prints");
        ensure_eq!(code, 0, "ctest prefork exits 0");
        Ok(())
    })();
    f.close();
    r
}

/// SKT3: a child finishes its parent's connection. The parent forks a child, writes, and exits first; the child's bytes follow the parent's and its close ends the stream cleanly.
pub fn a_child_finishes_its_parents_connection() -> Outcome {
    prefork_over_the_stack(
        "finish",
        include_str!("../../libc/tests/c/prefork_finish.expected"),
    )
}

/// SKT3: a child that closes or exits leaves the parent's connection alone, with `SO_LINGER {1, 0}` set (only the last close is the reset), and sees the option.
pub fn a_child_that_exits_leaves_the_parents_connection_alone() -> Outcome {
    prefork_over_the_stack(
        "leave",
        include_str!("../../libc/tests/c/prefork_leave.expected"),
    )
}

/// SKT3: a program started by `posix_spawn` serves the listener it inherited, after its starter closed its own copy (the program has no view of `/svc/net`: it makes no new socket).
pub fn an_exec_ed_program_serves_an_inherited_listener() -> Outcome {
    prefork_over_the_stack(
        "serve",
        include_str!("../../libc/tests/c/prefork_serve.expected"),
    )
}

/// SKT3: a program started `inetd`-style, the connection as its 0, 1 and 2: reads, writes, stdio and error output go over it, and the time-outs and the lingering close came with it.
pub fn an_inetd_style_program_is_served_by_the_connection_at_0_1_and_2() -> Outcome {
    prefork_over_the_stack(
        "inetd",
        include_str!("../../libc/tests/c/prefork_inetd.expected"),
    )
}

/// SKT3: a pre-forked echo server: four workers accept from one listener, every one of eight clients is served once.
pub fn a_pre_forked_echo_server_serves_every_client_once() -> Outcome {
    prefork_over_the_stack(
        "echo",
        include_str!("../../libc/tests/c/prefork_echo.expected"),
    )
}

/// SKT3: two processes blocked in `recvfrom` on one datagram socket take one datagram each, and neither spins while the other holds the socket (each made a few system calls, counted
/// by the C library: a channel end's READABLE counts only what a read can take, NR8).
pub fn two_processes_receive_from_one_udp_socket_without_spinning() -> Outcome {
    prefork_over_the_stack(
        "udp",
        include_str!("../../libc/tests/c/prefork_udp.expected"),
    )
}

/// SKT3: a datagram socket another process connected elsewhere sends, with no address, to the peer it has now, in either direction.
pub fn a_connected_udp_socket_sends_to_the_peer_another_process_gave_it() -> Outcome {
    prefork_over_the_stack(
        "udppeer",
        include_str!("../../libc/tests/c/prefork_udppeer.expected"),
    )
}

/// SKT3: a socket two processes hold costs a call that finds its data or its room no more system calls than a socket one holds (the flags of the shared description are asked only after a would-block).
pub fn after_a_fork_a_call_that_finds_its_data_makes_no_more_system_calls() -> Outcome {
    prefork_over_the_stack(
        "cost",
        include_str!("../../libc/tests/c/prefork_cost.expected"),
    )
}

/// SKT3: a receive blocked here ends with the end of the stream when another process that holds the socket shuts its read half.
pub fn a_receive_blocked_here_ends_when_another_process_shuts_the_read_half() -> Outcome {
    prefork_over_the_stack(
        "shutrd",
        include_str!("../../libc/tests/c/prefork_shutrd.expected"),
    )
}

/// SKT3: a connected datagram socket a started program holds sends with no address to the peer it was connected to (the stack fills it in).
pub fn a_started_program_sends_on_a_connected_datagram_socket_with_no_address() -> Outcome {
    prefork_over_the_stack(
        "udpexec",
        include_str!("../../libc/tests/c/prefork_udpexec.expected"),
    )
}

// ---------------------------------------------------------------------------------------------------- S9 step 7b

/// Run a program from the boot image with `/svc` = a view of `net` (and extra namespace entries), collect its standard output
/// until it ends or `limit` ticks pass, and return `(exit code, output)`; the code is -9999 if it had to be killed.
fn run_with_svc(
    f: &mut Full,
    name: &[u8],
    args: &[&[u8]],
    extra_ns: Vec<(Vec<u8>, u64)>,
    limit: u64,
) -> Result<(i64, Vec<u8>), Detail> {
    let (p, out_mine) = spawn_with_svc(f, name, args, extra_ns)?;
    finish_with_svc(p, out_mine, limit)
}

/// Start `name` with `/svc` (the stack's `net` view) and `extra_ns`; its process handle and the read end of its stdout.
fn spawn_with_svc(
    f: &mut Full,
    name: &[u8],
    args: &[&[u8]],
    extra_ns: Vec<(Vec<u8>, u64)>,
) -> Result<(u64, u64), Detail> {
    spawn_with_svc_in(f, name, args, extra_ns, None)
}

/// [`spawn_with_svc`], and a working directory in the program's bundle (its path from the root and its connection).
fn spawn_with_svc_in(
    f: &mut Full,
    name: &[u8],
    args: &[&[u8]],
    extra_ns: Vec<(Vec<u8>, u64)>,
    cwd: Option<(&[u8], u64)>,
) -> Result<(u64, u64), Detail> {
    spawn_with_view_in(f, b"net", name, args, extra_ns, cwd)
}

/// [`spawn_with_svc`] with the stack's `view` name as `/svc`.
fn spawn_with_view(
    f: &mut Full,
    view: &[u8],
    name: &[u8],
    args: &[&[u8]],
    extra_ns: Vec<(Vec<u8>, u64)>,
) -> Result<(u64, u64), Detail> {
    spawn_with_view_in(f, view, name, args, extra_ns, None)
}

fn spawn_with_view_in(
    f: &mut Full,
    view: &[u8],
    name: &[u8],
    args: &[&[u8]],
    extra_ns: Vec<(Vec<u8>, u64)>,
    cwd: Option<(&[u8], u64)>,
) -> Result<(u64, u64), Detail> {
    let bi = boot_image_vmo()?;
    let (off, len) = image_entry(bi, name)?;
    let image = rt::spawn::ImageRef {
        vmo: bi,
        offset: off,
        len,
    };
    let (out_mine, out_theirs) = socket()?;
    let svc_view = f.view(view)?;
    let mut handles = vec![
        crate::std_bundle_in(None, Some(out_theirs), Some(out_theirs), cwd)?,
        svc_view.ch,
    ];
    let mut namespace = vec![(b"/svc".to_vec(), 1u32)];
    for (i, (n, h)) in extra_ns.into_iter().enumerate() {
        namespace.push((n, 2 + i as u32));
        handles.push(h);
    }
    let s = crate::startup_of_vecs(
        args.iter().map(|a| a.to_vec()).collect(),
        vec![],
        namespace,
        vec![(Role::Descriptors, 0)],
    );
    let bytes = s.encode_inline().map_err(|_| msg_at(line!()))?;
    let p = image.spawn(&bytes, &handles).map_err(|e| {
        let mut d = Detail::new();
        let _ = core::fmt::Write::write_fmt(&mut d, format_args!("spawn: {e:?}"));
        d
    })?;
    Ok((p, out_mine))
}

/// Read what a program spawned by `spawn_with_svc` writes until it ends (killed at `limit` ms), and its exit code (-9999 when killed).
fn finish_with_svc(p: u64, out_mine: u64, limit: u64) -> Result<(i64, Vec<u8>), Detail> {
    let mut got = Vec::new();
    let mut buf = [0u8; 2048];
    let until = sys::clock_get() + limit;
    let mut timed_out = false;
    loop {
        if sys::clock_get() >= until {
            timed_out = true;
            sys::process_kill(p, -1);
            break;
        }
        let w = sys::object_wait(
            out_mine,
            sig::READABLE | sig::PEER_CLOSED,
            sys::clock_get() + 500,
        );
        if w.status != 0 {
            continue;
        }
        match rt::io::read(out_mine, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    }
    wait_ended(p, 5000)?;
    let code = if timed_out {
        -9999
    } else {
        sys::process_exit_code(p).a1 as i64
    };
    sys::handle_close(p);
    sys::handle_close(out_mine);
    Ok((code, got))
}

fn relay(tag: &str, out: &[u8]) {
    for line in out.split(|&b| b == b'\n') {
        if line.starts_with(b"##FETCH") {
            let mut l = alloc::format!("s9: fetch|{tag}|").into_bytes();
            l.extend_from_slice(&line[..line.len().min(200)]);
            sys::debug_write(&l);
        }
    }
}

/// DL8 8E: `ping` and `netinfo`, the system set's tools that start as C programs, run from the boot image: each finds the stack through the `/svc`
/// handle it asks of the library before its start, and says its line on the descriptor it was given (`systools/src/tool.rs`).
pub fn net_ping_and_netinfo_run_as_programs() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s8: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let (code, out) = run_with_svc(&mut f, b"bin/netinfo", &[b"netinfo"], vec![], 10_000)?;
        ensure_eq!(code, 0, "netinfo exits 0");
        ensure!(
            out.starts_with(b"netinfo: addr=10.0.2.15 mask=255.255.255.0 gateway=10.0.2.2 "),
            "netinfo said {}",
            alloc::string::String::from_utf8_lossy(&out)
        );
        // (the first echo may go before the link is up and the gateway's address is known)
        let (code, out) = run_with_svc(
            &mut f,
            b"bin/ping",
            &[b"ping", b"-c", b"3", b"10.0.2.2"],
            vec![],
            15_000,
        )?;
        let text = alloc::string::String::from_utf8_lossy(&out);
        ensure_eq!(code, 0, "ping exits 0: {}", text);
        ensure!(
            text.contains("ping: reply from 10.0.2.2 ") && text.contains("ping: 3 sent, "),
            "ping said {}",
            text
        );
        Ok(())
    })();
    f.close();
    r
}

/// `fetch` against the host's own HTTP server (10.0.2.2, at the port the kernel line names: T195; started by the harness): the digest of a 256 KiB file comes out
/// the same as the host computed, by address, by name through the harness's DNS server (A, CNAME, a dropped first query that
/// the resolver retries), and the failure exits: 404, no such name, connection refused.
pub fn net_fetch_from_a_host_server() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        // is there a host server? (a harness without one skips this test, saying so)
        let (Some(http), Some(dns), Some(refused)) =
            (host_fixture(2), host_fixture(1), host_fixture(3))
        else {
            sys::debug_write(b"s9: no host HTTP, DNS or refused port (the kernel line names none): fetch tests skipped\n");
            return Ok(());
        };
        let by_addr = alloc::format!("http://10.0.2.2:{http}/file.bin");
        // (the probe's 4 s is the whole fetch, 256 KiB and all: behind the lossy relay the download alone can take longer, and its
        // timeout (exit 7) was read as "no server", skipping the test, which the harness then failed. There it gets 30 s.)
        let (secs, wait): (&[u8], u64) = if sys::debug_stat(9) != 0 {
            (b"30", 40_000)
        } else {
            (b"4", 12_000)
        };
        let probe = run_with_svc(
            &mut f,
            b"bin/fetch",
            &[b"fetch", b"-m", secs, by_addr.as_bytes()],
            vec![],
            wait,
        )?;
        if probe.0 == 4 || probe.0 == 7 {
            sys::debug_write(b"s9: no host HTTP server on its port (the harness did not start one): fetch tests skipped\n");
            return Ok(());
        }
        ensure_eq!(probe.0, 0, "a plain fetch by address");
        relay("addr", &probe.1);
        let dns = alloc::format!("10.0.2.2:{dns}");
        let dns = dns.as_bytes();
        for (tag, host) in [
            ("name", "files.test"),
            ("cname", "alias.test"),
            ("retry", "slow.test"),
        ] {
            let url = alloc::format!("http://{host}:{http}/file.bin");
            let url = url.as_bytes();
            let (code, out) = run_with_svc(
                &mut f,
                b"bin/fetch",
                &[b"fetch", b"--sha256", b"--dns", dns, url],
                vec![],
                30_000,
            )?;
            relay(tag, &out);
            ensure_eq!(code, 0, "fetch by name ({tag})");
        }
        let (code, out) = run_with_svc(
            &mut f,
            b"bin/fetch",
            &[b"fetch", b"--sha256", by_addr.as_bytes()],
            vec![],
            30_000,
        )?;
        relay("addr", &out);
        ensure_eq!(code, 0, "fetch by address with a digest");
        let (code, _) = run_with_svc(
            &mut f,
            b"bin/fetch",
            &[
                b"fetch",
                alloc::format!("http://10.0.2.2:{http}/nosuch").as_bytes(),
            ],
            vec![],
            15_000,
        )?;
        ensure_eq!(code, 5, "a 404 is exit 5");
        let (code, _) = run_with_svc(
            &mut f,
            b"bin/fetch",
            &[b"fetch", b"--dns", dns, b"http://nosuch.test/"],
            vec![],
            15_000,
        )?;
        ensure_eq!(code, 3, "NXDOMAIN is exit 3");
        let (code, _) = run_with_svc(
            &mut f,
            b"bin/fetch",
            // (the harness's own refused port: a fixed one was once this boot's host TCP server's, red epic gate 47906332086)
            &[
                b"fetch",
                alloc::format!("http://10.0.2.2:{refused}/").as_bytes(),
            ],
            vec![],
            20_000,
        )?;
        ensure_eq!(code, 4, "a refused connection is exit 4");
        let (code, _) = run_with_svc(
            &mut f,
            b"bin/fetch",
            &[b"fetch", b"https://10.0.2.2/"],
            vec![],
            5000,
        )?;
        ensure_eq!(code, 2, "https is refused");
        sys::debug_write(b"s9: fetch tests done\n");
        Ok(())
    })();
    f.close();
    r
}

/// `httpd` serving a directory of the memory filesystem for the host's own HTTP client (through `hostfwd=tcp`): the harness
/// downloads a 200,000-byte file, reads the index, gets 404, 405, 400 (`..`, an encoded `..`, a body), 414, 431 and 505, sends
/// HEAD, hangs up mid-head, and downloads 32 files at once; then `httpd` quits after its 45 connections. Before the client starts, `httpd` idles for three seconds and
/// its CPU time is read (NLIM3: the 2 ms nap it had cost about 1,500 wakes).
pub fn net_httpd_for_the_host() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let pool_before = netd_counter(&mut cfg, proto::net::netd_stat::POOL_USED)?;
        // the files: a memory filesystem's /tmp is the web root
        let (_fsd, mut root, _bi) = start_memfsd()?;
        let mut tmp = root
            .open(b"tmp", pfl::DIRECTORY, RW_DIR)
            .map_err(|e| msg_e(e, line!()))?;
        let blob: Vec<u8> = (0..200_000usize).map(|i| pattern(13, i)).collect();
        let mut file = tmp
            .open(b"file.bin", pfl::CREATE, prt::READ | prt::WRITE)
            .map_err(|e| msg_e(e, line!()))?;
        let mut off = 0u64;
        for c in blob.chunks(8192) {
            file.write(off, c).map_err(|e| msg_e(e, line!()))?;
            off += c.len() as u64;
        }
        let mut idx = tmp
            .open(b"index.html", pfl::CREATE, prt::READ | prt::WRITE)
            .map_err(|e| msg_e(e, line!()))?;
        idx.write(0, b"<html>hello from the OS</html>")
            .map_err(|e| msg_e(e, line!()))?;
        // (the host asks for it and gets 404: `httpd` follows no link)
        tmp.symlink(b"link", b"file.bin")
            .map_err(|e| msg_e(e, line!()))?;
        let www = tmp.clone_conn(RO_DIR).map_err(|e| msg_e(e, line!()))?;
        sys::debug_write(b"s9: httpd ready\n");
        let (p, out) = spawn_with_svc(
            &mut f,
            b"bin/httpd",
            &[b"httpd", b"-p", b"7778", b"--quit-after", b"45"],
            vec![(b"/www".to_vec(), www.ch)],
        )?;
        // NLIM3: with nothing to serve it sleeps on its port, with no deadline: the 2 ms nap it had cost about 1,500 wakes in these three
        // seconds. It is given a moment to start and settle first.
        nap(500)?;
        let c0 = sys::process_cpu_ns(p).a1 as u64;
        nap(3000)?;
        let c1 = sys::process_cpu_ns(p).a1 as u64;
        ensure!(
            c1.saturating_sub(c0) < 3_000_000,
            "an idle httpd used {} ns of CPU in 3 s",
            c1.saturating_sub(c0)
        );
        // (the host's client starts on this line: with the server idle-checked and waiting)
        sys::debug_write(b"s9: httpd idle checked\n");
        let (code, _) = finish_with_svc(p, out, 120_000)?;
        // (httpd quits once it has written its last answer and closed; the stack still owes the host the unacknowledged tail of those
        // answers and their FINs. Behind the lossy relay that takes retransmissions, and stopping the stack at once left one of the four
        // concurrent downloads waiting for bytes that would never come: the soak's lossy boot, seed 1 at two harts.)
        nap(drain_ms(300))?;
        ensure_eq!(code, 0, "httpd served its 45 connections and quit");
        // (T399: the nap is not the drain. Written is not delivered: the stack holds each answer's unsent and unacknowledged bytes in the pool until
        // the host has them, and a loaded host reads 32 downloads of 200 KB slowly, so the nap ended with the stack stopped under downloads that
        // were not done, and the host's client timed out. The pool is the stack's own account: the guest waits, bounded, until it is back to what
        // it held before the server ran, plus a margin (a connection holds at least 144 KiB of buffers until it is released, so 64 KiB hides none). An orphan the stack
        // still owes the host is aborted 20 s after its close at the latest: that, not this wait's 120 s, is the limit on a very slow host.)
        const SLACK: u64 = 64 * 1024;
        let mut used = netd_counter(&mut cfg, proto::net::netd_stat::POOL_USED)?;
        let until = sys::clock_get() + 120_000;
        let mut last = u64::MAX;
        while used > pool_before + SLACK && sys::clock_get() < until {
            if used != last {
                println!(
                    "httpd drain: the stack still holds {} bytes for the host",
                    used - pool_before
                );
                last = used;
            }
            nap(200)?;
            used = netd_counter(&mut cfg, proto::net::netd_stat::POOL_USED)?;
        }
        println!(
            "httpd drain: {} bytes held after the answers",
            used.saturating_sub(pool_before)
        );
        ensure!(
            used <= pool_before + SLACK,
            "the stack still held {} bytes of the 45 answers 120 s after the server quit",
            used - pool_before
        );
        Ok(())
    })();
    f.close();
    r
}

/// Nanoseconds in `cycles` of the `time` counter, at the rate the device tree gave the kernel (`debug_stat(105)`).
fn counter_ns(cycles: u64) -> u64 {
    (u128::from(cycles) * 1_000_000_000 / u128::from(sys::debug_stat(105).max(1))) as u64
}

/// One `Accept` called by hand on a listener's channel (SKT2): a fresh channel and socket pair whose far ends travel with the call. Returns the ends the client
/// keeps, the status the stack answered, and the reply's body.
fn accept_by_hand(lch: u64) -> Result<(u64, u64, i32, Vec<u8>), Detail> {
    let (cmine, ctheirs) = channel()?;
    let pair = ok(sys::socket_create(), "socket_create")?;
    let (smine, stheirs) = (pair.a1 as u64, pair.a2 as u64);
    let msg = proto::net::encode_accept(0, 0).map_err(|_| msg_at(line!()))?;
    let mut rep = [0u8; 64];
    let (n, _) = rt::rpc::call(
        lch,
        &msg,
        &[ctheirs, stheirs],
        &mut rep,
        &mut [],
        sys::clock_get() + 10_000,
    )
    .map_err(|_| msg_at(line!()))?;
    let Some((status, body)) = proto::net::decode_ep_reply(&rep[..n]) else {
        return Err(msg_at(line!()));
    };
    Ok((cmine, smine, status, body.to_vec()))
}

/// Is the listener's bit up on its channel?
fn bit_up(lch: u64) -> bool {
    sys::object_signals(lch).a1 as u32 & proto::net::LISTENER_WAITING != 0
}

/// A `Connect` called by hand on a stream's endpoint channel with a fresh socket pair: the end the client keeps, and the status the stack answered.
fn connect_by_hand(ch: u64, dst: [u8; 4], port: u16) -> Result<(u64, i32), Detail> {
    let sock = ok(sys::socket_create(), "socket_create")?;
    let (mine, theirs) = (sock.a1 as u64, sock.a2 as u64);
    let msg = proto::net::encode_connect(dst, port, 0, 0).map_err(|_| msg_at(line!()))?;
    let mut rep = [0u8; 64];
    let (n, _) = rt::rpc::call(
        ch,
        &msg,
        &[theirs],
        &mut rep,
        &mut [],
        sys::clock_get() + 10_000,
    )
    .map_err(|_| msg_at(line!()))?;
    let Some((status, _)) = proto::net::decode_ep_reply(&rep[..n]) else {
        return Err(msg_at(line!()));
    };
    Ok((mine, status))
}

/// SKT2: `Accept` is a call on the listener's channel that carries a fresh channel and socket pair, and takes the oldest waiting connection. With none waiting the
/// answer is `NONE_WAITING` and the stack closes the halves it was sent; the bit `LISTENER_WAITING` is up exactly while a connection waits (down before the answer that
/// empties the queue); two callers for one connection get one connection and one `NONE_WAITING`. (`Connect` is a call too: a second one on an established stream or
/// while connecting is `ALREADY_CONNECTED`, and the stack closes the socket it carried.)
pub fn net_accept_is_a_call_and_the_bit_says_when() -> Outcome {
    use proto::net as pn;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(8100, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let lch = l.channel();
        ensure!(!bit_up(lch), "the bit is down with nothing waiting");
        // nothing waits: NONE_WAITING, and the halves are closed by the stack
        let (c0, s0, status, _) = accept_by_hand(lch)?;
        ensure_eq!(status, pn::status::NONE_WAITING, "nothing waits");
        for h in [c0, s0] {
            ensure_eq!(
                sys::object_wait(h, sig::PEER_CLOSED, t(3000)).status,
                0,
                "the halves of an accept that took nothing are closed by the stack"
            );
            sys::handle_close(h);
        }
        // two arrivals: the bit rises (an event the waiter is woken by) and stays up until the second is taken
        let a = net
            .begin_connect([10, 0, 2, 15], 8100, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        let b = net
            .begin_connect([10, 0, 2, 15], 8100, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        a.finish_connect(t(5000)).map_err(|_| msg_at(line!()))?;
        b.finish_connect(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(lch, pn::LISTENER_WAITING, t(5000)).status,
            0,
            "a waiting connection raises the bit"
        );
        let (c1, s1, status, body) = accept_by_hand(lch)?;
        ensure_eq!(status, 0, "the first accept takes a connection");
        let (local, remote) = pn::decode_accept_reply(&body).ok_or_else(|| msg_at(line!()))?;
        ensure_eq!(local.1, 8100, "the reply names the listener's port");
        ensure!(remote.1 != 0, "and the peer's");
        ensure!(bit_up(lch), "one more waits: the bit stays up");
        let (c2, s2, status, _) = accept_by_hand(lch)?;
        ensure_eq!(status, 0, "the second accept takes the other");
        ensure!(!bit_up(lch), "the bit is down once the queue is empty");
        // two callers for one connection: the first gets it, the second NONE_WAITING
        let d = net
            .begin_connect([10, 0, 2, 15], 8100, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        d.finish_connect(t(5000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(lch, pn::LISTENER_WAITING, t(5000)).status,
            0,
            "the bit rises again"
        );
        let (c3, s3, st3, _) = accept_by_hand(lch)?;
        let (c4, s4, st4, _) = accept_by_hand(lch)?;
        ensure_eq!(
            (st3, st4),
            (0, pn::status::NONE_WAITING),
            "one connection, one taker"
        );
        ensure_eq!(
            sys::object_wait(s4, sig::PEER_CLOSED, t(3000)).status,
            0,
            "the late caller's socket is closed by the stack"
        );
        // Connect is a call with no cookie: a second Connect on an established stream is ALREADY_CONNECTED, and the stack closes the socket it carried
        let stream_ch = a.channel();
        let (smine, status) = connect_by_hand(stream_ch, [10, 0, 2, 15], 8100)?;
        ensure_eq!(
            status,
            pn::status::ALREADY_CONNECTED,
            "a second Connect on an established stream"
        );
        ensure_eq!(
            sys::object_wait(smine, sig::PEER_CLOSED, t(3000)).status,
            0,
            "the socket of the second Connect is closed by the stack"
        );
        // Connect repeated while the first is still Connecting (nothing answers at this address): ALREADY_CONNECTED, the repeat's socket closed; an Abort ends the
        // attempt with CONNECT_FAILED on the socket, and a repeat after that is still ALREADY_CONNECTED (the record stays)
        let pending = net
            .begin_connect([10, 0, 2, 77], 9, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        let pch = pending.channel();
        let (m1, status) = connect_by_hand(pch, [10, 0, 2, 77], 9)?;
        ensure_eq!(
            status,
            pn::status::ALREADY_CONNECTED,
            "a Connect repeated while Connecting"
        );
        ensure_eq!(
            sys::object_wait(m1, sig::PEER_CLOSED, t(3000)).status,
            0,
            "the socket of a Connect repeated while Connecting is closed"
        );
        pending.abort().map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            pending.finish_connect(t(5000)).is_err(),
            true,
            "an aborted Connect ends in the bit CONNECT_FAILED"
        );
        let (m2, status) = connect_by_hand(pch, [10, 0, 2, 77], 9)?;
        ensure_eq!(
            status,
            pn::status::ALREADY_CONNECTED,
            "a repeat after the failure"
        );
        ensure_eq!(
            sys::object_wait(m2, sig::PEER_CLOSED, t(3000)).status,
            0,
            "and its socket is closed"
        );
        for h in [c1, s1, c2, s2, c3, s3, c4, s4, smine, m1, m2] {
            sys::handle_close(h);
        }
        drop(l);
        Ok(())
    })();
    f.close();
    r
}

/// SKT2: a listener waits for the bit and nothing else. With nothing waiting `try_accept` is `WouldBlock` and `accept_wait` is the bit (a wait on it times out
/// and makes no call to the stack); a connection raises it and `accept` takes it; a connection arriving while the caller is not looking is still there. 300
/// connections queued at once are each accepted exactly once, in turn (the remote ports are all distinct), and the bit is down at the end.
pub fn a_listener_waits_for_the_bit_and_nothing_else() -> Outcome {
    const N: usize = 300;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream_with(8101, N, 0, (4096, 4096), t(3000))
            .map_err(|_| msg_at(line!()))?;
        ensure!(
            matches!(l.try_accept(), Err(rt::net::NetError::WouldBlock)),
            "nothing waits"
        );
        let (obj, mask) = l.accept_wait();
        ensure!(
            sys::object_wait(obj, mask, t(200)).status != 0,
            "a wait on the bit times out with nothing waiting"
        );
        let mut peers = Vec::new();
        for i in 0..N {
            let p = net
                .begin_connect([10, 0, 2, 15], 8101, 0, 4096, 4096, t(10_000))
                .map_err(|e| detail(&alloc::format!("peer {i}: begin_connect {e:?}")))?;
            peers.push(p);
        }
        for (i, p) in peers.iter().enumerate() {
            p.finish_connect(t(30_000))
                .map_err(|e| detail(&alloc::format!("peer {i}: finish_connect {e:?}")))?;
        }
        let mut seen = alloc::collections::BTreeSet::new();
        let mut held = Vec::new();
        for _ in 0..N {
            let s = l.accept(t(10_000)).map_err(|_| msg_at(line!()))?;
            let remote = s.remote().ok_or_else(|| msg_at(line!()))?;
            ensure!(seen.insert(remote), "a connection was accepted twice");
            held.push(s);
        }
        ensure_eq!(seen.len(), N, "every queued connection was accepted once");
        ensure_eq!(
            l.accept_calls() as usize,
            N,
            "one call for each connection: the bit is looked at first, and a call is made only when it is up and nobody else takes the connection"
        );
        ensure!(!l.is_waiting(), "the bit is down when the queue is empty");
        ensure!(
            matches!(l.try_accept(), Err(rt::net::NetError::WouldBlock)),
            "and nothing more waits"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SKT2: four processes block on one listener (each holds a duplicate of its channel) while a client makes 400 connections in waves of 50, each writing its own
/// number (1,000 until the sockets epic's gate of 2026-12-27, where the two tests of this kind were 46 of shard b's 320 s of guest time on a developer's machine: 400 are two rounds, and
/// every round has the four accepters racing for each arrival). Every connection is accepted once and none is lost: the four processes' counts add up to 400 and their sums of the numbers to the sum of 0 to 399. One
/// arrival raises a bit that every blocked process sees (the recorded exception to "no wake-all"), so a later one may make a pair and be told `NONE_WAITING`:
/// the calls made are at most four for each connection.
pub fn four_processes_accept_from_one_listener_and_lose_none() -> Outcome {
    const N: u32 = 400;
    const WAVE: u32 = 50;
    const ROUND: u32 = 200;
    const PROCS: usize = 4;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream_with(8103, N as usize, 0, (4096, 4096), t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut hands = Vec::new();
        for _ in 0..PROCS {
            let h = stream_proto::Hand::start_as(0, 174)?;
            let dup = ok(
                sys::handle_duplicate(l.channel(), rt::abi::rights::Rights::SAME.0),
                "duplicate the listener's channel",
            )?
            .a1 as u64;
            h.send_data(b'L', &l.port.to_le_bytes(), Some(dup))?;
            ensure_eq!(h.reply_within(5000)?.status, 0, "the holder was made");
            hands.push(h);
        }
        // Five rounds of 200 connections: in each the four processes accept until 1.5 s pass with nothing to accept, while this process keeps its clients open
        // (a client that closes the moment it has written is another matter: its connection was seen reset in the queue before anyone accepted it, under
        // this load; the clients here close after the accepters have taken everything).
        let (mut count, mut sum) = (0u32, 0u32);
        let mut calls = 0i64;
        let mut taken = [0u8; 128];
        for round in 0..N / ROUND {
            for h in &hands {
                h.send_data(b'R', &1500u16.to_le_bytes(), None)?;
            }
            let mut clients = Vec::new();
            let mut next = round * ROUND;
            while next < (round + 1) * ROUND {
                let mut wave = Vec::new();
                for _ in 0..WAVE {
                    let p = net
                        .begin_connect([10, 0, 2, 15], 8103, 0, 4096, 4096, t(30_000))
                        .map_err(|e| detail(&alloc::format!("begin_connect {e:?}")))?;
                    wave.push((next, p));
                    next += 1;
                }
                for (id, p) in &wave {
                    p.finish_connect(t(30_000))
                        .map_err(|e| detail(&alloc::format!("connection {id}: {e:?}")))?;
                    p.write_all(&id.to_le_bytes(), t(30_000))
                        .map_err(|e| detail(&alloc::format!("connection {id}: write {e:?}")))?;
                }
                clients.extend(wave);
            }
            calls = 0;
            for (i, h) in hands.iter().enumerate() {
                let rep = h.reply_within(60_000)?;
                println!(
                    "four accepters: round {round}: process {i} took {} connections, {} calls so far",
                    rep.a & 0xffff,
                    rep.status
                );
                ensure_eq!(rep.a >> 16, 0, "every connection taken was read");
                count += rep.a & 0xffff;
                calls += i64::from(rep.status);
                sum = sum.wrapping_add(rep.c);
                // (the numbers it took, as a bit for each: what is missing at the end is named)
                let w = sys::object_wait(h.ch, sig::READABLE, t(10_000));
                ensure_eq!(w.status, 0, "the holder's list of numbers");
                let mut b = [0u8; 129];
                let r = sys::channel_read(h.ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
                ensure_eq!((r.status, r.a1), (0, 129), "the list is 129 bytes");
                for (k, byte) in b[1..].iter().enumerate() {
                    taken[k] |= *byte;
                }
            }
            drop(clients);
        }
        let missing: Vec<u32> = (0..N)
            .filter(|&n| taken[n as usize / 8] & (1 << (n % 8)) == 0)
            .collect();
        println!("four accepters: missing {missing:?}");
        ensure_eq!(count, N, "every connection was accepted, and none twice");
        ensure_eq!(
            sum,
            (0..N).fold(0u32, |a, b| a.wrapping_add(b)),
            "each connection was served once: the numbers add up"
        );
        ensure!(
            calls <= 4 * i64::from(N),
            "at most four calls for each connection"
        );
        for h in hands {
            h.finish();
        }
        Ok(())
    })();
    f.close();
    r
}

/// SKT3 (a defect found in SKT2's review): the same four processes and one listener, but each of the 400 clients (1,000 until 2026-12-27) writes its number and closes at once (a wave of
/// 50 is dropped as soon as the next is wanted). Every connection is taken once and its number read, with the client's FIN behind the number: none is reset in the
/// queue. `netd_counter` 40 (`rst_sent`) and 43 (`orphan_reset`) are printed.
pub fn four_processes_accept_connections_whose_clients_wrote_and_closed() -> Outcome {
    const N: u32 = 400;
    const WAVE: u32 = 50;
    const PROCS: usize = 4;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream_with(8106, N as usize, 0, (4096, 4096), t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut hands = Vec::new();
        for _ in 0..PROCS {
            let h = stream_proto::Hand::start_as(0, 174)?;
            let dup = ok(
                sys::handle_duplicate(l.channel(), rt::abi::rights::Rights::SAME.0),
                "duplicate the listener's channel",
            )?
            .a1 as u64;
            h.send_data(b'L', &l.port.to_le_bytes(), Some(dup))?;
            ensure_eq!(h.reply_within(5000)?.status, 0, "the holder was made");
            hands.push(h);
        }
        // (they run until 3 s pass with nothing to accept)
        for h in &hands {
            h.send_data(b'R', &3000u16.to_le_bytes(), None)?;
        }
        let mut next = 0u32;
        while next < N {
            let mut wave = Vec::new();
            for _ in 0..WAVE.min(N - next) {
                let p = net
                    .begin_connect([10, 0, 2, 15], 8106, 0, 4096, 4096, t(30_000))
                    .map_err(|e| detail(&alloc::format!("begin_connect {e:?}")))?;
                wave.push((next, p));
                next += 1;
            }
            for (id, p) in &wave {
                p.finish_connect(t(30_000))
                    .map_err(|e| detail(&alloc::format!("connection {id}: {e:?}")))?;
                p.write_all(&id.to_le_bytes(), t(30_000))
                    .map_err(|e| detail(&alloc::format!("connection {id}: write {e:?}")))?;
            }
            // (each client closes now, with its number sent: its FIN follows the data)
            drop(wave);
        }
        let (mut count, mut unreadable, mut sum) = (0u32, 0u32, 0u32);
        let mut taken = [0u8; 128];
        for (i, h) in hands.iter().enumerate() {
            let rep = h.reply_within(120_000)?;
            println!(
                "closing clients: process {i} took {} connections ({} accepted and then unreadable) in {} calls",
                rep.a & 0xffff,
                rep.a >> 16,
                rep.status
            );
            count += rep.a & 0xffff;
            unreadable += rep.a >> 16;
            sum = sum.wrapping_add(rep.c);
            let w = sys::object_wait(h.ch, sig::READABLE, t(10_000));
            ensure_eq!(w.status, 0, "the holder's list of numbers");
            let mut b = [0u8; 129];
            let r = sys::channel_read(h.ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
            ensure_eq!((r.status, r.a1), (0, 129), "the list is 129 bytes");
            for (k, byte) in b[1..].iter().enumerate() {
                taken[k] |= *byte;
            }
        }
        for (id, what) in [
            (40u16, "rst_sent"),
            (42, "listen_overflow"),
            (43, "orphan_reset"),
            (54, "no_memory"),
        ] {
            println!(
                "closing clients: netd {what} = {}",
                netd_counter(&mut cfg, id)?
            );
        }
        let missing: Vec<u32> = (0..N)
            .filter(|&n| taken[n as usize / 8] & (1 << (n % 8)) == 0)
            .collect();
        println!("closing clients: missing {missing:?}");
        ensure_eq!(unreadable, 0, "no connection was reset in the queue");
        ensure_eq!(count, N, "every connection was accepted, and none twice");
        ensure_eq!(
            sum,
            (0..N).fold(0u32, |a, b| a.wrapping_add(b)),
            "each connection was served once: the numbers add up"
        );
        for h in hands {
            h.finish();
        }
        Ok(())
    })();
    f.close();
    r
}

/// SKT2 (OD442 (5)): a connection is matched with an accept whose caller is then found gone (the stack is started with `FAULT=caller-gone`, which takes the first
/// answer to have found no caller; the call itself was answered, and its halves are closed by the stack). The connection is put back as it was: the bit is up, the
/// pool's use is what it was before the match (the charges came back in the order that has room for them), and the next accept takes the connection and the data
/// it had received.
pub fn an_accepter_that_dies_after_the_match_loses_no_connection() -> Outcome {
    gone_or_refused(b"caller-gone", 8104, 0)
}

/// SKT2 (OD442 (1)): an accept the stack refuses (`FAULT=refuse-accept` asks the first match to charge the caller more than any pool holds, so the ledger refuses it
/// for real) is `NO_BUFFERS`, closes the halves it carried and leaves the connection waiting at the head with the bit up and the pool's use as it was; the next
/// accept takes the connection and its data.
pub fn a_refused_accept_leaves_the_connection_waiting() -> Outcome {
    gone_or_refused(b"refuse-accept", 8105, proto::net::status::NO_BUFFERS)
}

/// The two tests above: `status` is what the first accept is answered (0: the call was answered and the stack found its caller gone after).
fn gone_or_refused(fault: &[u8], port: u16, status: i32) -> Outcome {
    use proto::net as pn;
    let Some(mut f) = start_full_opts(false, Some(fault))? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(port, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let lch = l.channel();
        let c = net
            .connect_stream([10, 0, 2, 15], port, 0, 0, 0, t(5000))
            .map_err(|_| msg_at(line!()))?;
        c.write_all(b"hello", t(3000))
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(lch, pn::LISTENER_WAITING, t(5000)).status,
            0,
            "the connection waits"
        );
        // (what the data and its acknowledgement hold has settled, and the figure is read once before to settle the stack's own answer to the question)
        let _ = netd_counter(&mut cfg, pn::netd_stat::POOL_USED)?;
        nap(300)?;
        let before = netd_counter(&mut cfg, pn::netd_stat::POOL_USED)?;
        let (c1, s1, got, _) = accept_by_hand(lch)?;
        ensure_eq!(got, status, "the first accept's answer");
        for h in [c1, s1] {
            ensure_eq!(
                sys::object_wait(h, sig::PEER_CLOSED, t(3000)).status,
                0,
                "the halves the call carried are closed by the stack"
            );
            sys::handle_close(h);
        }
        ensure_eq!(
            sys::object_wait(lch, pn::LISTENER_WAITING, t(5000)).status,
            0,
            "the bit is up: the connection still waits"
        );
        nap(300)?;
        let after = netd_counter(&mut cfg, pn::netd_stat::POOL_USED)?;
        println!("pool use before the match {before}, after the put-back {after}");
        ensure_eq!(
            after,
            before,
            "the pool's use is what it was before the match"
        );
        let s = l.accept(t(5000)).map_err(|_| msg_at(line!()))?;
        let mut buf = [0u8; 5];
        let mut n = 0;
        while n < 5 {
            n += s
                .read(&mut buf[n..], t(5000))
                .map_err(|_| msg_at(line!()))?;
        }
        ensure_eq!(
            &buf,
            b"hello",
            "the next accept took the connection and its data"
        );
        ensure!(!l.is_waiting(), "and the bit is down after it");
        Ok(())
    })();
    f.close();
    r
}

/// SKT2 (OD442): an edge-triggered binding on the listener hears every arrival, also one that comes while the bit is already up: each arrival sets the bit again.
pub fn an_edge_triggered_listener_hears_every_arrival() -> Outcome {
    use proto::net as pn;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(8111, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let port = ok(sys::port_create(), "port_create")?.a1 as u64;
        let b = sys::port_bind_flags(
            port,
            l.channel(),
            pn::LISTENER_WAITING,
            5,
            rt::abi::port_flags::EDGE,
        );
        ensure_eq!(b.status, 0, "bind the listener's bit, edge-triggered");
        ensure!(
            sys::port_wait(port, t(200)).status != 0,
            "nothing is reported with nothing waiting"
        );
        let mut peers = Vec::new();
        for _ in 0..3 {
            let p = net
                .begin_connect([10, 0, 2, 15], 8111, 0, 0, 0, t(5000))
                .map_err(|_| msg_at(line!()))?;
            p.finish_connect(t(5000)).map_err(|_| msg_at(line!()))?;
            // (the first arrival raises the bit; each later one finds it up and must still be heard)
            ensure_eq!(
                sys::port_wait(port, t(5000)).status,
                0,
                "an arrival is reported, whether or not the bit was up"
            );
            peers.push(p);
        }
        sys::handle_close(port);
        Ok(())
    })();
    f.close();
    r
}

// ---- SIO5: netd driven by readiness (T330) ----

/// The value of `netd`'s own counter `id`.
fn netd_counter(cfg: &mut rt::net::Net, id: u16) -> Result<u64, Detail> {
    let stats = cfg
        .stats(sys::clock_get() + 5000)
        .map_err(|_| msg_at(line!()))?;
    stats
        .iter()
        .find(|s| s.0 == id)
        .map(|s| s.1)
        .ok_or_else(|| msg_at(line!()))
}

/// Idle loopback connections through one stack: `PER_ACCOUNT` pairs on each client connection (a handful of listeners keep each one's
/// channels few), the smallest buffers.
#[derive(Default)]
struct Idle {
    nets: Vec<(rt::net::Net, rt::net::Listener)>,
    pairs: Vec<(rt::net::Stream, rt::net::Stream)>,
}

const PER_ACCOUNT: usize = 14;

impl Idle {
    fn grow(&mut self, f: &mut Full, pairs: usize) -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        while self.pairs.len() < pairs {
            let port = 7100 + (self.pairs.len() / PER_ACCOUNT) as u16;
            if self.pairs.len().is_multiple_of(PER_ACCOUNT) {
                let net = f.connect(b"net")?;
                // (small buffers, which the listener's connections have; one accept posted, and each `accept` posts the next)
                let l = net
                    .listen_stream_with(port, PER_ACCOUNT, 0, (4096, 4096), t(3000))
                    .map_err(|_| msg_at(line!()))?;
                self.nets.push((net, l));
            }
            let (net, l) = self.nets.last().ok_or_else(|| msg_at(line!()))?;
            let c = net
                .connect_stream([10, 0, 2, 15], port, 0, 4096, 4096, t(5000))
                .map_err(|e| {
                    let mut d = Detail::new();
                    let n = self.pairs.len();
                    let _ = core::fmt::Write::write_fmt(&mut d, format_args!("pair {n}: {e:?}"));
                    d
                })?;
            let s = l.accept(t(5000)).map_err(|_| msg_at(line!()))?;
            self.pairs.push((c, s));
        }
        Ok(())
    }

    /// `netd`'s connection work for `rounds` one-byte round trips on the first pair.
    fn work_of_exchanges(&mut self, cfg: &mut rt::net::Net, rounds: u32) -> Result<u64, Detail> {
        let t = |n: u64| sys::clock_get() + n;
        let (c, s) = self.pairs.first_mut().ok_or_else(|| msg_at(line!()))?;
        let before = netd_counter(cfg, proto::net::netd_stat::CONN_WORK)?;
        let mut b = [0u8; 1];
        for _ in 0..rounds {
            c.write_all(b"q", t(5000)).map_err(|_| msg_at(line!()))?;
            read_exact(s, &mut b, t(5000)).map_err(|_| msg_at(line!()))?;
            s.write_all(b"a", t(5000)).map_err(|_| msg_at(line!()))?;
            read_exact(c, &mut b, t(5000)).map_err(|_| msg_at(line!()))?;
        }
        // (the delayed acknowledgements go out)
        nap(600)?;
        Ok(netd_counter(cfg, proto::net::netd_stat::CONN_WORK)? - before)
    }
}

/// SIO5: with 100 idle connections and no traffic, `netd` wakes only for the timers that are due (and for whatever the network itself
/// sends it, and for the two requests that ask it): it has no poll.
pub fn idle_netd_does_not_wake() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        use proto::net::netd_stat::{TIMER_WAKES, WAKES};
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut idle = Idle::default();
        idle.grow(&mut f, 50)?;
        nap(1500)?;
        let t = sys::clock_get() + 5000;
        let value = |s: &[(u16, u64)], id: u16| s.iter().find(|x| x.0 == id).map_or(0, |x| x.1);
        let rx = |s: &[(u16, u64)]| counter(s, "rx_frames");
        let before = cfg.stats(t).map_err(|_| msg_at(line!()))?;
        nap(3000)?;
        let after = cfg
            .stats(sys::clock_get() + 5000)
            .map_err(|_| msg_at(line!()))?;
        let (wakes, timers, frames) = (
            value(&after, WAKES) - value(&before, WAKES),
            value(&after, TIMER_WAKES) - value(&before, TIMER_WAKES),
            rx(&after) - rx(&before),
        );
        println!("netd idle: {wakes} wakes in 3 s, {timers} for timers, {frames} frames from the network");
        ensure!(value(&before, WAKES) > 0, "the counter counts");
        // (idle connections have no timers: a stack that spins on an overdue one would count its passes as timers')
        ensure!(
            timers <= 2 && wakes <= timers + frames + 2,
            "{wakes} wakes in 3 s of no traffic, {timers} for timers and {frames} for frames"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SIO5: what a packet makes `netd` do does not grow with its idle connections: the same exchanges cost the same beside 16 of them
/// and beside 224 (the pool's 256 channels hold no more stream endpoints than that).
pub fn netd_work_per_packet_does_not_grow_with_idle_connections() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        const ROUNDS: u32 = 32;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut idle = Idle::default();
        idle.grow(&mut f, 8)?;
        nap(1500)?;
        let few = idle.work_of_exchanges(&mut cfg, ROUNDS)?;
        idle.grow(&mut f, 112)?;
        nap(1500)?;
        let many = idle.work_of_exchanges(&mut cfg, ROUNDS)?;
        println!("netd work for {ROUNDS} round trips: {few} beside 16 idle connections, {many} beside 224");
        ensure!(few >= u64::from(ROUNDS), "the counter counts ({few})");
        ensure!(
            many <= few + few / 2,
            "{ROUNDS} round trips cost {few} beside 16 idle connections and {many} beside 224"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SIO5: a socket's end that netd hears of in the same wake as its channel's is not lost. A listener dropped with connections nobody
/// accepted closes each one's channel and then its socket; the connections here (big buffers, as many as the small stack's pool takes) hold
/// most of the pool, so the next ones connect only when their charges have come back, which must not wait for a drain to give up (20 s).
pub fn net_dropped_streams_give_their_reservations_back() -> Outcome {
    let Some(mut f) = start_full_small(SMALL_NETD_PAGES)? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let server = f.connect(b"net")?;
        let client = f.connect(b"net")?;
        // as many 128 KiB-buffer accepts as fit the pool, about (an accepted side is charged two 256 KiB chunks and its ranges)
        let n = (netd_counter(&mut cfg, proto::net::netd_stat::POOL_BYTES)? / 8 * 7 / 560_000)
            .max(1) as usize; // (an eighth of the pool is the frame budget)
        for round in 0..6u16 {
            // (the listener's backlog holds the connections: 128 KiB buffers each, none accepted)
            let l = server
                .listen_stream_with(7300 + round, n, 0, (131_072, 131_072), t(3000))
                .map_err(|_| msg_at(line!()))?;
            let mut held = Vec::new();
            for i in 0..n {
                let c = client
                    .connect_stream([10, 0, 2, 15], 7300 + round, 0, 4096, 4096, t(5000))
                    .map_err(|e| {
                        let mut d = Detail::new();
                        let _ = core::fmt::Write::write_fmt(
                            &mut d,
                            format_args!("round {round} connect {i}: {e:?}"),
                        );
                        d
                    })?;
                held.push(c);
            }
            // (the handshakes are done at both ends before the listener goes)
            nap(100)?;
            drop(l);
            drop(held);
        }
        Ok(())
    })();
    f.close();
    r
}

/// NR15: a client of the stack whose socket pair was made by `hand` (a process of a job with a small IPC quota): the bytes queued toward the
/// client are charged to the hand's job, whoever reads them, and the hand reads them when told (`'Q'`: it folds what it reads into a hash).
/// `Connect` goes to `port` on this machine; the endpoint channel (its notices) is returned.
fn hand_connect(net: &rt::net::Net, hand: &stream_proto::Hand, port: u16) -> Result<u64, Detail> {
    use proto::net as pn;
    let end = hand
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    let (mine, theirs) = channel()?;
    let (status, _) = net
        .call(
            &pn::Request::Open {
                kind: pn::kind::TCP_STREAM,
                local_port: 0,
                local_addr: [0; 4],
                oflags: 0,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            },
            Some(theirs),
            sys::clock_get() + 5000,
        )
        .map_err(|_| msg_at(line!()))?;
    ensure_eq!(status, pn::status::OK, "the endpoint is opened");
    let msg = pn::encode_connect([10, 0, 2, 15], port, 0, 0).map_err(|_| msg_at(line!()))?;
    let mut rep = [0u8; 64];
    let (n, _) = rt::rpc::call(
        mine,
        &msg,
        &[end],
        &mut rep,
        &mut [],
        sys::clock_get() + 5000,
    )
    .map_err(|_| msg_at(line!()))?;
    ensure_eq!(
        pn::decode_ep_reply(&rep[..n]).map(|r| r.0),
        Some(pn::status::OK),
        "the connect started"
    );
    Ok(mine)
}

/// FNV-1a over `data`, as the hand's `'Q'` computes it.
fn fnv1a(data: impl Iterator<Item = u8>) -> u32 {
    data.fold(2_166_136_261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16_777_619)
    })
}

/// NR15, NET15: a stream whose client holds unread bytes at its limit waits for the client's read, with no timer in the stack. A client in a
/// job whose kernel-byte limit leaves 40 KiB of pages beyond its socket (IPK2: the pages are the maker's kernel bytes) does not read while the peer sends a megabyte; the
/// stack's write into its socket is taken in part, then refused for the limit with bytes unread (SHOULD_WAIT, NR14), and it waits on the socket's WRITABLE, and the client's reads bring the rest, every
/// byte in order (the hash). The stack's `client_write_wait` counter rose, and no write was refused with nothing unread (`client_quota_wait`, which resets the stream).
pub fn net_a_stream_at_its_clients_quota_resumes_when_the_client_reads() -> Outcome {
    use proto::net::netd_stat::{CLIENT_QUOTA_WAIT, CLIENT_WRITE_WAIT};
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(8210, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let root = root_job()?;
        let poor = stream_proto::ipc_job(root, u64::MAX)?;
        let hand = stream_proto::Hand::start(poor)?;
        let ch = hand_connect(&net, &hand, 8210)?;
        pin_kernel_bytes_plus(poor, 10 * rt::abi::limits::SOCKET_PAGE_COST)?;
        let s = l.accept(t(5000)).map_err(|_| msg_at(line!()))?;
        let (wait0, refused0) = (
            netd_counter(&mut cfg, CLIENT_WRITE_WAIT)?,
            netd_counter(&mut cfg, CLIENT_QUOTA_WAIT)?,
        );
        const TOTAL: usize = 1 << 20;
        let data: Vec<u8> = (0..TOTAL).map(|i| pattern(7, i)).collect();
        let mut sent = 0;
        // the client does not read: the bytes go until every buffer of the path and the client's quota are full, and then nothing moves
        loop {
            match s.try_write(&data[sent..(sent + 4096).min(TOTAL)]) {
                Ok(n) => sent += n,
                Err(NetError::WouldBlock) => {
                    if sys::object_wait(s.socket(), sig::WRITABLE, t(500)).status != 0 {
                        break;
                    }
                }
                Err(e) => return Err(detail(&format!("write while the client holds off: {e:?}"))),
            }
            ensure!(sent < TOTAL, "the whole megabyte went in with no reader");
        }
        let waited = netd_counter(&mut cfg, CLIENT_WRITE_WAIT)? - wait0;
        ensure!(
            waited >= 1,
            "the stack's write into the client's socket ran out of room (refused, or taken in part) and it waited ({waited})"
        );
        // (the stack waits for the client's read on the socket's WRITABLE: across a second of the stall no timer wakes it)
        let timers0 = netd_counter(&mut cfg, proto::net::netd_stat::TIMER_WAKES)?;
        nap(1000)?;
        let timers = netd_counter(&mut cfg, proto::net::netd_stat::TIMER_WAKES)? - timers0;
        ensure!(
            timers <= 4,
            "{timers} timer wakes in a second of a stalled client"
        );
        // the client reads: the stack's wait ends on the socket's WRITABLE, and the rest comes
        let (mut got, mut hash) = (0usize, 0u32);
        let until = t(60_000);
        while got < TOTAL {
            ensure!(sys::clock_get() < until, "{got} of {TOTAL} bytes arrived");
            let q = hand.cmd(b'Q', 0, None)?;
            ensure_eq!(q.status, 0, "the client's reads end with no more now");
            (got, hash) = (got + q.a as usize, q.c);
            if sent < TOTAL {
                match s.try_write(&data[sent..(sent + 16384).min(TOTAL)]) {
                    Ok(n) => sent += n,
                    Err(NetError::WouldBlock) => {}
                    Err(e) => return Err(detail(&format!("write after the reads: {e:?}"))),
                }
            }
            if q.a == 0 {
                sys::object_wait(s.socket(), sig::WRITABLE, t(100));
            }
        }
        ensure_eq!(got, TOTAL, "every byte arrived");
        ensure_eq!(
            hash,
            fnv1a(data.iter().copied()),
            "in order, none lost or repeated"
        );
        ensure_eq!(
            netd_counter(&mut cfg, CLIENT_QUOTA_WAIT)? - refused0,
            0,
            "no write was refused with nothing unread: the stream was never reset"
        );
        drop(s);
        sys::handle_close(ch);
        hand.finish();
        sys::handle_close(poor);
        sys::handle_close(root);
        Ok(())
    })();
    f.close();
    r
}

/// NR15, NET15 (owner's decision of 2026-12-20, IPK2): a client whose job has no kernel bytes left (the limit is its pair) is **not** reset: its empty socket takes a write of up to
/// `PIPE_BUF` whatever the job has left (the reserve page was paid with the pair), so the stack's data arrives, the stream stays up, and `client_quota_wait` counts nothing
/// (a write refused with nothing unread is now only the machine's NO_MEMORY). Another client's stream is unaffected. (Before IPK2 a spent quota with nothing unread was QUOTA, the
/// stream was reset with reason 3 and this test was `net_a_client_with_no_quota_left_is_reset_not_retried`.)
pub fn net_a_client_at_a_spent_limit_keeps_its_stream() -> Outcome {
    use proto::net::netd_stat::CLIENT_QUOTA_WAIT;
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let l = net
            .listen_stream(8220, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let (by_c, mut by_s, _by_l) = pair(&mut net, 8221)?;
        let root = root_job()?;
        let poor = stream_proto::ipc_job(root, u64::MAX)?;
        let hand = stream_proto::Hand::start(poor)?;
        let ch = hand_connect(&net, &hand, 8220)?;
        // the job's limit is its pair: no page beyond the reserve of each end
        pin_kernel_bytes_plus(poor, 0)?;
        let s = l.accept(t(5000)).map_err(|_| msg_at(line!()))?;
        let refused0 = netd_counter(&mut cfg, CLIENT_QUOTA_WAIT)?;
        let data: Vec<u8> = (0..4096).map(|i| pattern(5, i)).collect();
        s.write_all(&data, t(5000)).map_err(|_| msg_at(line!()))?;
        let (mut got, mut hash) = (0usize, 0u32);
        let until = t(10_000);
        while got < data.len() {
            ensure!(sys::clock_get() < until, "{got} of 4096 bytes arrived");
            let q = hand.cmd(b'Q', 0, None)?;
            ensure_eq!(
                q.status,
                0,
                "the client's reads end with no more now (not closed)"
            );
            (got, hash) = (got + q.a as usize, q.c);
            if q.a == 0 {
                nap(20)?;
            }
        }
        ensure_eq!(hash, fnv1a(data.iter().copied()), "the bytes, in order");
        ensure_eq!(
            netd_counter(&mut cfg, CLIENT_QUOTA_WAIT)? - refused0,
            0,
            "no write was refused with nothing unread: the stream was never reset"
        );
        // another client of the stack is unaffected
        by_c.write_all(b"hello", t(5000))
            .map_err(|_| msg_at(line!()))?;
        let mut got = [0u8; 5];
        read_exact(&mut by_s, &mut got, t(5000)).map_err(|_| msg_at(line!()))?;
        ensure_eq!(&got, b"hello", "another stream still carries data");
        sys::handle_close(ch);
        drop(s);
        hand.finish();
        sys::handle_close(poor);
        sys::handle_close(root);
        Ok(())
    })();
    f.close();
    r
}

// ---- SKT1: a connection's state is bits on its socket and a record in the stack (S9-SPEC 2026-12-20, item 3 and following) ----

/// A thread's own copy of a handle to a connection, for the tests below: the stream is boxed, the thread reads through the pointer and ends with the answer.
static SKT_STREAM: AtomicU64 = AtomicU64::new(0);
/// What the thread's read said: 0 not yet, 1 end of stream, 2 a reset (`Stack(CONN_RESET)`), 3 data, 4 anything else.
static SKT_READ: AtomicU64 = AtomicU64::new(0);

extern "C" fn skt_blocked_reader(_: usize) -> ! {
    // SAFETY: the pointer is of a boxed `Stream` that the test frees only after this thread has ended.
    let s = unsafe { &*(SKT_STREAM.load(Ordering::SeqCst) as *const rt::net::Stream) };
    let mut b = [0u8; 16];
    let said = match s.read(&mut b, u64::MAX) {
        Ok(0) => 1,
        Err(Stack(proto::net::status::CONN_RESET)) => 2,
        Ok(_) => 3,
        Err(_) => 4,
    };
    SKT_READ.store(said, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A reset is a bit on the socket that every holder sees (SKT1): a thread blocked in a read on one handle, this thread on a second handle of the same
/// connection, and a third look at the stack's record (`Query`) all say reset; none of them says end of file, and a read repeated after the first is the same
/// (the bit is a level, never cleared).
pub fn two_threads_and_two_handles_see_one_reset() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7300)?;
        let c2 = c.duplicate().map_err(|_| msg_at(line!()))?;
        let boxed = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(c2));
        SKT_STREAM.store(boxed as u64, Ordering::SeqCst);
        SKT_READ.store(0, Ordering::SeqCst);
        let th = new_thread(skt_blocked_reader, 0)?;
        nap_ticks(100);
        ensure_eq!(
            SKT_READ.load(Ordering::SeqCst),
            0,
            "the reader is blocked, with nothing to read"
        );
        ensure!(!c.was_reset(), "no reset yet");
        s.abort().map_err(|_| msg_at(line!()))?;
        let w = sys::object_wait(th, sig::TERMINATED, t(5000));
        ensure_eq!(w.status, 0, "the blocked reader ended");
        ensure_eq!(
            SKT_READ.load(Ordering::SeqCst),
            2,
            "the other thread's read, on the other handle, ends with a reset"
        );
        let mut b = [0u8; 8];
        for _ in 0..2 {
            ensure_eq!(
                c.read(&mut b, t(2000)).err(),
                Some(Stack(proto::net::status::CONN_RESET)),
                "this handle's read is a reset, and a read again is the same"
            );
        }
        ensure!(c.was_reset(), "the RESET bit is up on this handle");
        // SAFETY: the box made above; its reader has ended.
        let c2 = unsafe { alloc::boxed::Box::from_raw(boxed) };
        ensure!(c2.was_reset(), "and on the other handle");
        let q = c.query(false).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            q.state,
            proto::net::query_state::OVER,
            "the stack's record says the connection is over"
        );
        sys::handle_close(th);
        Ok(())
    })();
    f.close();
    r
}

/// Read `s` until the stream ends: the bytes it gave, and whether the end was clean.
fn read_to_the_end(s: &rt::net::Stream, deadline: u64) -> Result<(usize, bool), Detail> {
    let mut got = 0;
    let mut b = [0u8; 512];
    loop {
        match s.read(&mut b, deadline) {
            Ok(0) => return Ok((got, true)),
            Ok(n) => got += n,
            Err(Stack(proto::net::status::CONN_RESET)) => return Ok((got, false)),
            Err(_) => return Err(msg_at(line!())),
        }
    }
}

/// The signal word of a stream's data socket at the moment its end first shows (WRITE_CLOSED or PEER_CLOSED): `object_wait` answers the word that ended the wait, so what is in it
/// is what a reader that sees the end sees. SKT1's order rule (SC3: the signals, not `Stream::read`, which cannot tell a holder's own `shutdown(SHUT_RD)` from the stack's end): the bit
/// FIN is in that very word.
fn word_at_the_end(s: &rt::net::Stream, deadline: u64) -> Result<u32, Detail> {
    let w = sys::object_wait(s.socket(), sig::WRITE_CLOSED | sig::PEER_CLOSED, deadline);
    ensure_eq!(w.status, 0, "the end shows");
    Ok(w.a1 as u32)
}

/// The clean end of a stream is never taken for a reset (SKT1: the stack sets the bit FIN before it shuts the socket, and the reader takes the end of
/// the stream as clean only with the bit): 280 connections over loopback (1,000 until 2026-12-27: the seven lengths and the two ways of ending meet every 14, so 280 is twenty of each pair), each ending in a different way (a shutdown, a close, with the data written
/// just before), every one read to a clean end; and, when the harness has its HTTP server, eight of the host's own, ended by the host (behind the lossy
/// relay in a lossy boot: the FIN is retransmitted, reordered and duplicated, and is still never a reset).
pub fn a_clean_end_is_never_taken_for_a_reset() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let l = net
            .listen_stream(7301, 4, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        for i in 0..280usize {
            let c = net
                .connect_stream([10, 0, 2, 15], 7301, 0, 0, 0, t(10_000))
                .map_err(|_| msg_at(line!()))?;
            let s = l.accept(t(10_000)).map_err(|_| msg_at(line!()))?;
            let data = [pattern(5, i); 256];
            let n = 1 + (i % 7) * 37;
            s.write_all(&data[..n], t(5000))
                .map_err(|_| msg_at(line!()))?;
            if i % 2 == 0 {
                s.shutdown_write();
                drop(s);
            } else {
                drop(s);
            }
            let word = word_at_the_end(&c, t(10_000))?;
            ensure!(
                proto::net::bits::is_clean_end(word),
                "connection {i}: the end showed without the bit FIN in the same word (taken for a reset)"
            );
            let (got, clean) = read_to_the_end(&c, t(10_000))?;
            ensure!(
                clean,
                "connection {i}: the end of the stream was taken for a reset"
            );
            ensure_eq!(got, n, "connection {i}: every byte, then the end");
            ensure!(!c.was_reset(), "connection {i}: no RESET bit");
        }
        drop(l);
        if let Some(port) = host_fixture(2) {
            for i in 0..8 {
                let c = match net.connect_stream([10, 0, 2, 2], port, 0, 0, 0, t(15_000)) {
                    Ok(c) => c,
                    Err(_) => return Err(msg_at(line!())),
                };
                c.write_all(b"GET /nosuch HTTP/1.0\r\n\r\n", t(10_000))
                    .map_err(|_| msg_at(line!()))?;
                let (got, clean) = read_to_the_end(&c, t(30_000))?;
                ensure!(got > 0, "host fetch {i}: an answer came");
                ensure!(
                    clean,
                    "host fetch {i}: the host's FIN was taken for a reset"
                );
            }
        }
        Ok(())
    })();
    f.close();
    r
}

/// `SO_ERROR` is taken once, in the stack, for every holder (SKT1): a connect to a closed port ends in the bit CONNECT_FAILED; the first holder to ask for the
/// error (taking it) gets the stack's reason, the second holder gets none, and asking without taking changes nothing.
pub fn so_error_is_taken_once() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let net = f.connect(b"net")?;
        let c = net
            .begin_connect([10, 0, 2, 15], 7399, 0, 0, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        let c2 = c.duplicate().map_err(|_| msg_at(line!()))?;
        let (obj, mask) = c.connect_wait();
        ensure_eq!(
            sys::object_wait(obj, mask, t(5000)).status,
            0,
            "the connect has an outcome"
        );
        ensure_eq!(c.link(), rt::net::Link::Failed, "the bit says it failed");
        let peek = c.query(false).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            peek.error,
            proto::net::status::CONN_REFUSED,
            "looking at the error does not take it"
        );
        let first = c2.query(true).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            first.error,
            proto::net::status::CONN_REFUSED,
            "the first holder to take it gets the refusal"
        );
        let second = c.query(true).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            second.error,
            0,
            "the second holder gets none: it was taken once"
        );
        ensure_eq!(
            c.link(),
            rt::net::Link::Failed,
            "the bit stays up (a level)"
        );
        // (a connect asked again after the error was taken: Linux's ECONNABORTED, not a reset nobody saw)
        ensure_eq!(
            c.connect_error(),
            Stack(proto::net::status::ABORTED),
            "the error was taken: what is left of it is an abort"
        );
        Ok(())
    })();
    f.close();
    r
}

/// A close that lingers waits for the peer, and leaves another holder alone (SKT1, OD442(6)): `WatchDrain` raises DRAINED only when the peer has
/// acknowledged every byte the socket holds. With the peer not reading and its window full the bit stays down; another holder of the connection keeps
/// writing and reading meanwhile; the peer reads, the bit rises, and nothing was shut down (the peer sees no end of stream) .
pub fn a_lingering_close_waits_for_the_peer_and_leaves_another_holder_alone() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7302)?;
        let other = c.duplicate().map_err(|_| msg_at(line!()))?;
        // fill the path with the peer not reading: until a write is refused for room and nothing moves
        let block = [0x5au8; 4096];
        let mut sent = 0usize;
        loop {
            match c.try_write(&block) {
                Ok(n) => sent += n,
                Err(NetError::WouldBlock) => {
                    if sys::object_wait(c.socket(), sig::WRITABLE, t(400)).status != 0 {
                        break;
                    }
                }
                Err(_) => return Err(msg_at(line!())),
            }
            ensure!(sent < 8 << 20, "the path took 8 MiB with no reader");
        }
        c.watch_drain().map_err(|_| msg_at(line!()))?;
        ensure!(
            sys::object_wait(c.socket(), proto::net::bits::DRAINED, t(400)).status != 0,
            "the socket is not drained while the peer holds the bytes unread"
        );
        // another holder is undisturbed: it can still look at the stack's record, and the connection is up
        let q = other.query(false).map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            q.state,
            proto::net::query_state::ESTABLISHED,
            "the other holder finds the connection still established"
        );
        ensure!(!other.was_reset(), "and not reset");
        // the peer reads everything: the bit rises
        let mut got = 0usize;
        let mut b = [0u8; 8192];
        let until = t(20_000);
        while got < sent {
            match s.try_read(&mut b) {
                Ok(n) => got += n,
                Err(NetError::WouldBlock) => {
                    let (o, m) = s.read_wait();
                    ensure_eq!(
                        sys::object_wait(o, m, until).status,
                        0,
                        "the peer's reads got every byte"
                    );
                }
                Err(_) => return Err(msg_at(line!())),
            }
        }
        ensure_eq!(
            sys::object_wait(c.socket(), proto::net::bits::DRAINED, t(10_000)).status,
            0,
            "DRAINED rises once the peer has acknowledged every byte"
        );
        // nothing was shut down: the peer has no end of stream, and the other holder can still write
        ensure_eq!(
            s.try_read(&mut b).err(),
            Some(NetError::WouldBlock),
            "no end of stream at the peer: the drain shut nothing down"
        );
        other
            .write_all(b"still here", t(3000))
            .map_err(|_| msg_at(line!()))?;
        let mut ten = [0u8; 10];
        read_exact(
            &mut s.duplicate().map_err(|_| msg_at(line!()))?,
            &mut ten,
            t(3000),
        )
        .map_err(|_| msg_at(line!()))?;
        ensure_eq!(&ten, b"still here", "the other holder's write arrives");
        // a second drain, with the peer holding unread bytes again, is not answered by the bit the first one left (`WatchDrain` is a call that clears it)
        let mut again = 0usize;
        loop {
            match c.try_write(&block) {
                Ok(n) => again += n,
                Err(NetError::WouldBlock) => {
                    if sys::object_wait(c.socket(), sig::WRITABLE, t(400)).status != 0 {
                        break;
                    }
                }
                Err(_) => return Err(msg_at(line!())),
            }
            ensure!(again < 8 << 20, "the path took 8 MiB with no reader");
        }
        c.watch_drain().map_err(|_| msg_at(line!()))?;
        ensure!(
            !c.is_drained(),
            "the second drain does not start drained: the bit of the first was cleared"
        );
        ensure!(
            sys::object_wait(c.socket(), proto::net::bits::DRAINED, t(400)).status != 0,
            "and it is not raised while the peer holds the new bytes unread"
        );
        Ok(())
    })();
    f.close();
    r
}

/// A stack that dies resets every connection (SKT1: its death is the socket's PEER_CLOSED with neither FIN nor RESET): an established pair, a connection still
/// connecting and an accepted one all read as a reset at once, none as an end of stream, and a connect that never completed has failed.
pub fn a_stack_that_dies_resets_every_connection() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c1, s1, _l1) = pair(&mut net, 7303)?;
        let (c2, s2, _l2) = pair(&mut net, 7304)?;
        let pending = net
            .begin_connect([10, 0, 2, 77], 9, 0, 0, 0, t(3000))
            .map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            pending.link(),
            rt::net::Link::Connecting,
            "a connect to nowhere is still under way"
        );
        ensure!(sup_restart(&f, 1), "netsup answers the restart");
        let mut b = [0u8; 8];
        for (name, s) in [("c1", &c1), ("s1", &s1), ("c2", &c2), ("s2", &s2)] {
            let r = s.read(&mut b, t(5000));
            ensure_eq!(
                r.err(),
                Some(Stack(proto::net::status::CONN_RESET)),
                "{name}: a reset when the stack dies, never end of file"
            );
            ensure!(s.was_reset(), "{name}: it reads as reset");
        }
        let (o, m) = pending.connect_wait();
        ensure_eq!(
            sys::object_wait(o, m, t(5000)).status,
            0,
            "the connect that was under way has an outcome"
        );
        ensure_eq!(pending.link(), rt::net::Link::Failed, "and it is a failure");
        Ok(())
    })();
    f.close();
    r
}

/// SKT1 count: a blocking read that has to sleep makes no port. A thread blocked in `Stream::read` costs the job exactly what a thread blocked in a plain
/// `object_wait` on the same socket costs (its own thread object and handle, and nothing else).
pub fn a_blocking_read_that_sleeps_makes_no_port() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7305)?;
        let root = root_job()?;
        extern "C" fn plain_waiter(_: usize) -> ! {
            // SAFETY: the pointer is of a boxed `Stream` that the test frees only after this thread has ended.
            let s = unsafe { &*(SKT_STREAM.load(Ordering::SeqCst) as *const rt::net::Stream) };
            sys::object_wait(
                s.socket(),
                signals::READABLE | signals::PEER_CLOSED,
                u64::MAX,
            );
            sys::thread_exit(0)
        }
        let boxed = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(c));
        SKT_STREAM.store(boxed as u64, Ordering::SeqCst);
        let mut deltas = [0u64; 2];
        for (k, body) in [
            plain_waiter as extern "C" fn(usize) -> !,
            skt_blocked_reader as extern "C" fn(usize) -> !,
        ]
        .into_iter()
        .enumerate()
        {
            SKT_READ.store(0, Ordering::SeqCst);
            let before = job_use(root, R::Objects)?.0;
            let th = new_thread(body, 0)?;
            nap_ticks(150);
            deltas[k] = job_use(root, R::Objects)?.0 - before;
            s.write_all(b"x", t(3000)).map_err(|_| msg_at(line!()))?;
            ensure_eq!(
                sys::object_wait(th, sig::TERMINATED, t(5000)).status,
                0,
                "the sleeper woke"
            );
            sys::handle_close(th);
            // (the byte the reader took is gone; the plain waiter left it)
            if k == 0 {
                let mut b = [0u8; 4];
                // SAFETY: the box made above; no thread uses it now.
                let c = unsafe { &*boxed };
                ensure_eq!(c.read(&mut b, t(2000)), Ok(1), "the byte is there");
            }
        }
        ensure_eq!(
            deltas[1],
            deltas[0],
            "a read that sleeps costs the job what a plain wait costs: no port"
        );
        // SAFETY: the box made above; its threads have ended.
        drop(unsafe { alloc::boxed::Box::from_raw(boxed) });
        sys::handle_close(root);
        Ok(())
    })();
    f.close();
    r
}

/// SKT1: a signal ends a blocked `recv`, `accept` and `connect` with EINTR (`ctest sockets-eintr`, `libc/tests/c/sockets.c`: a SIGALRM handler without
/// SA_RESTART, a timer 100 ms after each call blocks), a connect that was cut short is still under way (EALREADY), and the program's own `SO_RCVTIMEO` is the
/// only EAGAIN. Every blocking socket call waits in one place (`wait_on`), so one test of the three is a test of the one.
pub fn a_signal_ends_a_blocked_recv_accept_and_connect_with_eintr() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let got = run_ctest_over_the_stack(&mut f, b"sockets-eintr")?;
        for what in [
            &b"ok: a signal ends a blocked accept with EINTR"[..],
            b"ok: a signal ends a blocked recv with EINTR",
            b"ok: a signal ends a blocked connect with EINTR",
            b"ok: SO_RCVTIMEO is the deadline: EAGAIN",
        ] {
            ensure!(
                got.windows(what.len()).any(|w| w == what),
                "the C test printed its check"
            );
        }
        Ok(())
    })();
    f.close();
    r
}

/// SKT4: a program that asks for a large receive buffer (`SO_RCVBUF`) holds more than the kernel socket's 64 KiB it has not read (`ctest msgs rcvbuf`, `libc/tests/c/msgs.c`): the stack keeps its own
/// buffer at the size asked, and the library sets its own end's capacity (`socket_set_capacity`) to the figure `getsockopt` reports, so that a large window is not throttled by
/// the default. The stack never grows the client's end (OD442 (2)); a program that wants a larger window sets `SO_RCVBUF`. **What is true (T409, OD457):** the program makes the pair
/// (`rt::net`), so the pages of its end are charged to the program's job, not to the stack's, and what one program's buffer can reach does not depend on what the stack's other connections
/// hold. The end holds **all of the capacity it was given**, to the page (the test requires 400,000 to 403,999 bytes): the fill was 62 to 79 percent of it until the kernel's cause was found
/// (a write that began in the tail page and went on into new pages linked its first page with a dead head of the tail's free bytes, and the queue counts pages: `kcore/tests/socket_port_model.rs`,
/// `a_queue_filled_by_writes_of_any_size_holds_its_whole_capacity`). It prints what a Linux host's build prints (`msgs_rcvbuf.expected`).
pub fn a_large_receive_buffer_fills_past_64_kib() -> Outcome {
    const WANT: &[u8] = include_bytes!("../../libc/tests/c/msgs_rcvbuf.expected");
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let got = run_ctest_over_the_stack(&mut f, b"msgs rcvbuf")?;
        ensure!(
            got == WANT,
            "ctest msgs rcvbuf prints the host's transcript"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SKT4: `ctest msgs` (`libc/tests/c/msgs.c`): `readv`, `writev`, `sendmsg`, `recvmsg`, `sendmmsg`, `recvmmsg`, `MSG_PEEK`, `MSG_WAITALL`, `MSG_TRUNC`, `FIONREAD` and `SHUT_RD` of a `socketpair`,
/// on a `socketpair`, a UDP socket and a TCP stream over loopback. It prints what a Linux host's build prints (`msgs.expected`) and exits 0.
pub fn net_a_c_program_uses_vectors_messages_and_peek_as_linux_does() -> Outcome {
    const WANT: &[u8] = include_bytes!("../../libc/tests/c/msgs.expected");
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let _warm = f.connect(b"net")?;
        let got = run_ctest_over_the_stack(&mut f, b"msgs")?;
        if got != WANT {
            // (the lines of the program's output that are not in the transcript, and the transcript's that are not in the output)
            let (a, b): (Vec<&[u8]>, Vec<&[u8]>) = (
                got.split(|&b| b == b'\n').collect(),
                WANT.split(|&b| b == b'\n').collect(),
            );
            for (tag, these, others) in
                [(&b"skt4: extra|"[..], &a, &b), (b"skt4: missing|", &b, &a)]
            {
                for line in these.iter().filter(|l| !others.contains(l)) {
                    let mut l = tag.to_vec();
                    l.extend_from_slice(&line[..line.len().min(200)]);
                    sys::debug_write(&l);
                }
            }
        }
        ensure!(got == WANT, "ctest msgs prints the host's transcript");
        Ok(())
    })();
    f.close();
    r
}

/// A close that lingers after the connection has finished cleanly in both directions does not wait (review of SKT1): the core has dropped the connection,
/// it holds nothing unacknowledged, and `WatchDrain` raises DRAINED at once.
pub fn a_lingering_close_after_a_clean_finish_does_not_wait() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7306)?;
        c.shutdown_write();
        ensure_eq!(
            read_to_the_end(&s, t(5000))?,
            (0, true),
            "the peer sees the end"
        );
        s.shutdown_write();
        ensure_eq!(
            read_to_the_end(&c, t(5000))?,
            (0, true),
            "and so does this end"
        );
        c.watch_drain().map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(
                c.socket(),
                proto::net::bits::DRAINED | sig::PEER_CLOSED,
                t(3000)
            )
            .status,
            0,
            "a finished connection is drained at once"
        );
        Ok(())
    })();
    f.close();
    r
}

/// A reset that follows the peer's FIN loses none of the bytes before it and does not spoil the end (S9-SPEC item 6 as amended 2026-12-26, T404; Linux's
/// `SOCK_DONE` before the socket error): the reader gets every byte, and then a clean 0. The RESET bit is up all the same (a write would fail).
pub fn a_reset_after_the_fin_leaves_the_bytes_and_a_clean_end() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7307)?;
        s.write_all(&[7u8; 100], t(3000))
            .map_err(|_| msg_at(line!()))?;
        s.shutdown_write();
        ensure_eq!(
            sys::object_wait(c.socket(), proto::net::bits::FIN, t(5000)).status,
            0,
            "the FIN arrives after the bytes"
        );
        s.abort().map_err(|_| msg_at(line!()))?;
        ensure_eq!(
            sys::object_wait(c.socket(), proto::net::bits::RESET, t(5000)).status,
            0,
            "and then a reset"
        );
        let (got, clean) = read_to_the_end(&c, t(3000))?;
        ensure_eq!(got, 100, "every byte before the FIN is read");
        ensure!(clean, "and then a clean end of the stream, not an error");
        ensure!(c.was_reset(), "the RESET bit is up");
        Ok(())
    })();
    f.close();
    r
}

/// SC1 (S9-SPEC 8.2, amendment 2026-12-26 (seventh)): `SetOption` and `Abort` are calls answered at once with the stack's status, so `set_option` returns the
/// stack's refusal (it was `Ok` for an option the stack never took), a call that returned was applied (`Query` shows it), and `Abort` answers `OK`.
pub fn net_a_stream_option_the_stack_refuses_fails() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, _s, _l) = pair(&mut net, 7401)?;
        let refused = Some(Stack(proto::net::status::BAD_REQUEST));
        ensure_eq!(
            c.set_option(99, 1).err(),
            refused,
            "an option the stack does not keep"
        );
        ensure_eq!(
            c.set_option(proto::net::option::NODELAY, 2).err(),
            refused,
            "a value the stack refuses"
        );
        ensure_eq!(
            c.set_option(proto::net::option::SND_BUF, 1).err(),
            refused,
            "a buffer size below the least"
        );
        ensure!(
            !c.query(false).map_err(|_| msg_at(line!()))?.linger_abort,
            "a refused option is not set"
        );
        // (a call that returned was applied: the next call sees it)
        c.set_option(proto::net::option::LINGER_ABORT, 1)
            .map_err(|_| msg_at(line!()))?;
        ensure!(
            c.query(false).map_err(|_| msg_at(line!()))?.linger_abort,
            "LINGER_ABORT is in force when its call returns"
        );
        c.set_option(proto::net::option::NODELAY, 1)
            .map_err(|_| msg_at(line!()))?;
        ensure!(
            c.query(false).map_err(|_| msg_at(line!()))?.nodelay,
            "NODELAY is in force when its call returns"
        );
        c.abort().map_err(|_| msg_at(line!()))?;
        c.abort().map_err(|_| msg_at(line!()))?; // idempotent
        Ok(())
    })();
    f.close();
    r
}

/// SC1: `SO_LINGER {1,0}` set by its call is a reset at the peer when the descriptor closes: the option is in force when the call returns, and netd serves no
/// queue before it chooses between a FIN and an RST.
pub fn net_a_linger_reset_needs_no_drain_of_the_endpoint_channel() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7402)?;
        c.set_option(proto::net::option::LINGER_ABORT, 1)
            .map_err(|_| msg_at(line!()))?;
        drop(c);
        let (_, clean) = read_to_the_end(&s, t(5000))?;
        ensure!(!clean, "the peer sees a reset, not a clean end");
        Ok(())
    })();
    f.close();
    r
}

/// SC1: a stream's endpoint channel carries calls and nothing else: a `SetOption` written plainly (no reply id) is a violation, and netd ends the channel.
pub fn net_a_plain_write_on_a_stream_endpoint_channel_is_a_violation() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, _s, _l) = pair(&mut net, 7403)?;
        let o = proto::net::encode_set_option(proto::net::option::LINGER_ABORT, 1)
            .map_err(|_| msg_at(line!()))?;
        let w = sys::channel_write(c.channel(), o.as_ptr(), o.len(), core::ptr::null(), 0);
        ensure_eq!(st(w), Some(S::Ok), "the plain write");
        ensure_eq!(
            sys::object_wait(c.channel(), sig::PEER_CLOSED, t(5000)).status,
            0,
            "netd ends the channel"
        );
        Ok(())
    })();
    f.close();
    r
}

/// SC3 (item 3 of the review): a client that shut its read side and then closed is gone, and what the peer sends after is reset, as Linux resets data for an orphaned socket that shut its
/// receive side. (The kernel answers a write into the shut end BAD_STATE before PEER_CLOSED, so the close has to be looked at.) Before the close the peer's bytes are discarded and nothing is reset.
pub fn net_a_client_that_shut_read_and_closed_resets_what_the_peer_sends_next() -> Outcome {
    let Some(mut f) = start_full()? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7404)?;
        c.shutdown_read();
        // (the connection goes on, and what comes is discarded: nothing is reset while the client's end is open)
        s.write_all(&[7u8; 4096], t(3000))
            .map_err(|_| msg_at(line!()))?;
        nap(50)?;
        ensure!(
            !s.was_reset(),
            "bytes after SHUT_RD do not reset the connection"
        );
        // (the client's socket closes and its channel stays open: the stack's own look at the socket is all there is to tell it that nobody will read: the kernel answers its write
        // BAD_STATE before PEER_CLOSED, and only the look at PEER_CLOSED turns that into a reset. With the channel closed too the stream is draining and a release resets the
        // data anyway, which is why this test does not close it)
        let mut c = c;
        c.close_socket_only();
        nap(50)?;
        // (the peer sends again: with the client gone nobody will read it, so the stack answers with a reset)
        let mut reset = false;
        for _ in 0..200 {
            if s.write(&[9u8; 512], t(3000)).is_err() || s.was_reset() {
                reset = true;
                break;
            }
            nap(10)?;
        }
        ensure!(
            reset,
            "what the peer sends after the client shut read and closed was not reset"
        );
        Ok(())
    })();
    f.close();
    r
}

/// The negative control of `a_clean_end_is_never_taken_for_a_reset` (SKT1's mutation check): a stack started with `FAULT=late-fin` shuts the client's socket and
/// only then raises the bit FIN, with a gap, and the end shows with no FIN in the word that shows it (SC3: at the signal level, since `Stream::read` cannot tell it from a holder's own `SHUT_RD`). The check the other test makes must see it.
pub fn a_fin_raised_after_the_shutdown_is_taken_for_a_reset() -> Outcome {
    let Some(mut f) = start_full_opts(false, Some(b"late-fin"))? else {
        sys::debug_write(b"s9: no network device on this machine: net tests skipped\n");
        return Ok(());
    };
    let r = (|| -> Outcome {
        let t = |n: u64| sys::clock_get() + n;
        let mut cfg = f.connect(b"net-config")?;
        configure_static(&mut cfg)?;
        let mut net = f.connect(b"net")?;
        let (c, s, _l) = pair(&mut net, 7308)?;
        s.write_all(b"data", t(3000)).map_err(|_| msg_at(line!()))?;
        drop(s);
        let word = word_at_the_end(&c, t(5000))?;
        // (the stack holds the bit FIN back until this bit is set on its end of the socket: the gap is the test's, not a spin the reader has to win)
        let _ = sys::object_signal_peer(c.socket(), 0, 1 << 24);
        ensure!(
            !proto::net::bits::is_clean_end(word),
            "the order rule is what keeps a clean end from reading as a reset: with the bit raised late the end showed with no FIN in its word"
        );
        Ok(())
    })();
    f.close();
    r
}
