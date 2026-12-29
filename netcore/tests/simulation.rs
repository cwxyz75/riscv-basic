//! H6 of NET-SPEC 12.1: deterministic simulation. Two cores over a link with seeded loss, duplication, reordering
//! and delay, a random mix of sends, receives and endpoint opens and closes. Properties: every delivered datagram
//! equals one that was sent, none reaches the wrong endpoint, ARP converges once frames get through, and no table or
//! queue ever exceeds its bound. A failing seed is printed and reproduces exactly (`SEED=n cargo test`).
mod common;
use common::{CoreExt, Event};
use netcore::*;
use netsim::{Faults, Link, Rng};
use std::collections::{BTreeMap, BTreeSet};

const MAC: [[u8; 6]; 2] = [[0x52, 0x54, 0, 0, 0, 1], [0x52, 0x54, 0, 0, 0, 2]];
const IP: [[u8; 4]; 2] = [[10, 0, 2, 15], [10, 0, 2, 20]];

#[global_allocator]
static ALLOCATOR: failalloc::Failing = failalloc::Failing;

/// Run one call of the core; in a run with a refusing allocator (`storm`), one call in three has an allocation refused (and sometimes every one
/// after it).
fn call<T>(storm: &mut Option<Rng>, f: impl FnOnce() -> T) -> T {
    let Some(rng) = storm else { return f() };
    if rng.below(3) != 0 {
        return f();
    }
    failalloc::start(1 + rng.below(3) as usize);
    failalloc::set_persist(rng.below(4) == 0);
    failalloc::arm();
    let r = f();
    failalloc::disarm();
    failalloc::set_persist(false);
    r
}

/// What each node of the storm may hold in frames.
const FRAME_BUDGET: usize = 64 * 1024;

struct Node {
    core: Core,
    /// endpoint id -> its UDP port
    ports: BTreeMap<EpId, u16>,
    echoes: BTreeSet<EpId>,
}

struct World {
    nodes: [Node; 2],
    link: Link,
    now: Instant,
    /// every datagram sent: (from node, to port, payload)
    sent: BTreeSet<(usize, u16, Vec<u8>)>,
    delivered: u64,
    /// The source of refused allocations, in a run that has them.
    storm: Option<Rng>,
}

struct Wire<'a> {
    link: &'a mut Link,
    from: usize,
    now: Instant,
}
impl Device for Wire<'_> {
    fn tx(&mut self, frame: &[u8]) -> bool {
        failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.link.send(self.from, self.now, frame);
        failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
}

impl World {
    fn new(seed: u64, faults: Faults) -> World {
        let mk = |i: usize| {
            let mut core = Core::new(MAC[i]);
            core.set_frame_budget(FRAME_BUDGET);
            core.link(true);
            core.configure(
                Config {
                    addr: IP[i],
                    mask: [255, 255, 255, 0],
                    gateway: [0; 4],
                    dns: [0; 4],
                },
                0,
            );
            Node {
                core,
                ports: BTreeMap::new(),
                echoes: BTreeSet::new(),
            }
        };
        World {
            nodes: [mk(0), mk(1)],
            link: Link::new(seed, faults),
            now: 0,
            sent: BTreeSet::new(),
            delivered: 0,
            storm: None,
        }
    }

    fn apply(&mut self, i: usize, events: Vec<Event>, ctx: &str) {
        for ev in events {
            match ev {
                Event::Deliver {
                    ep, payload, src, ..
                } => {
                    let port = *self.nodes[i]
                        .ports
                        .get(&ep)
                        .unwrap_or_else(|| panic!("{ctx}: delivery to an unknown endpoint {ep}"));
                    assert_eq!(src, IP[1 - i], "{ctx}: wrong source address");
                    assert!(
                        self.sent.contains(&(1 - i, port, payload.clone())),
                        "{ctx}: delivered a datagram that was never sent to port {port}: {payload:?}"
                    );
                    self.delivered += 1;
                }
                Event::EchoReply { ep, .. } => {
                    assert!(
                        self.nodes[i].echoes.contains(&ep),
                        "{ctx}: an echo reply for an endpoint that is not an echo endpoint"
                    );
                }
                Event::Notice { .. } | Event::UdpError { .. } => {}
            }
        }
    }

    /// Move time forward to `t`, delivering what arrives and running the timers and egress of both nodes.
    fn run_to(&mut self, t: Instant, ctx: &str) {
        loop {
            let next = [
                self.link.next_arrival(),
                self.nodes[0].core.next_deadline(),
                self.nodes[1].core.next_deadline(),
            ]
            .into_iter()
            .flatten()
            .filter(|&x| x > self.now && x <= t)
            .min();
            match next {
                Some(n) => self.now = n,
                None => {
                    self.now = t;
                }
            }
            self.pump(ctx);
            if self.now >= t {
                break;
            }
        }
    }

    fn pump(&mut self, ctx: &str) {
        for _ in 0..4 {
            for (to, frame) in self.link.due(self.now) {
                let core = &mut self.nodes[to].core;
                let now = self.now;
                let ev = call(&mut self.storm, || core.ingress(&frame, now));
                self.apply(to, ev, ctx);
            }
            for i in 0..2 {
                let mut w = Wire {
                    link: &mut self.link,
                    from: i,
                    now: self.now,
                };
                let core = &mut self.nodes[i].core;
                let now = self.now;
                let (_, ev) = call(&mut self.storm, || core.egress(&mut w, now, 1000));
                self.apply(i, ev, ctx);
            }
            self.bounds(ctx);
        }
    }

    fn bounds(&self, ctx: &str) {
        for n in &self.nodes {
            assert!(
                n.core.arp_len() + n.core.resolving_len() <= NEIGH_MAX,
                "{ctx}: neighbour table over its bound"
            );
            assert!(
                n.core.tx_queue_len() <= TX_QUEUE_MAX,
                "{ctx}: transmit queue over its bound"
            );
            if let Err(e) = n.core.check_frame_bytes() {
                panic!("{ctx}: the frame counts disagree with the queues: {e}");
            }
            assert!(
                n.core.frames_held() <= FRAME_BUDGET / FRAME_SLOT_BYTES,
                "{ctx}: frames held over the budget"
            );
            assert_eq!(
                n.core.endpoint_count(),
                n.ports.len() + n.echoes.len(),
                "{ctx}: endpoint bookkeeping"
            );
        }
    }
}

fn run_seed(seed: u64, steps: usize, refusing: bool) -> u64 {
    let mut rng = Rng::new(seed);
    let faults = Faults {
        loss_pct: rng.below(30),
        dup_pct: rng.below(15),
        reorder_pct: rng.below(30),
        min_delay: 0,
        max_delay: 3 * MS,
        ..Faults::NONE
    };
    let mut w = World::new(seed, faults);
    w.storm = refusing.then(|| Rng::new(seed ^ 0xfa11));
    let mut counter = 0u32;
    for step in 0..steps {
        let ctx = format!("seed {seed} step {step} faults {faults:?}");
        let i = rng.below(2) as usize;
        match rng.below(10) {
            0 | 1 => {
                // open a UDP endpoint on a small set of ports (so they collide and are reused)
                let port = if rng.below(4) == 0 {
                    0
                } else {
                    7000 + rng.below(6) as u16
                };
                let core = &mut w.nodes[i].core;
                let opened = call(&mut w.storm, || core.open_udp(port, None, false));
                if let Ok((ep, p)) = opened {
                    assert!(
                        w.nodes[i].ports.values().all(|&q| q != p),
                        "{ctx}: port {p} bound twice"
                    );
                    w.nodes[i].ports.insert(ep, p);
                } else if opened != Err(BindError::NoMemory) {
                    assert!(
                        w.nodes[i].ports.values().any(|&q| q == port),
                        "{ctx}: a bind failed for a free port"
                    );
                }
            }
            2 => {
                let eps: Vec<EpId> = w.nodes[i].ports.keys().copied().collect();
                if !eps.is_empty() {
                    let ep = eps[rng.below(eps.len() as u64) as usize];
                    let core = &mut w.nodes[i].core;
                    call(&mut w.storm, || core.close(ep));
                    w.nodes[i].ports.remove(&ep);
                }
            }
            3 => {
                let core = &mut w.nodes[i].core;
                if let Ok((ep, _)) = call(&mut w.storm, || core.open_echo(false)) {
                    w.nodes[i].echoes.insert(ep);
                }
            }
            4..=7 => {
                let eps: Vec<EpId> = w.nodes[i].ports.keys().copied().collect();
                if let Some(&ep) = eps.get(rng.below(eps.len().max(1) as u64) as usize) {
                    let dport = 7000 + rng.below(6) as u16;
                    counter += 1;
                    let len = rng.below(300) as usize;
                    let mut payload = counter.to_be_bytes().to_vec();
                    payload.extend((0..len).map(|k| (k as u8) ^ (counter as u8)));
                    w.sent.insert((i, dport, payload.clone()));
                    let now = w.now;
                    let core = &mut w.nodes[i].core;
                    let _ = call(&mut w.storm, || {
                        core.send_udp(ep, IP[1 - i], dport, &payload, counter, now)
                    });
                }
            }
            8 => {
                let eps: Vec<EpId> = w.nodes[i].echoes.iter().copied().collect();
                if let Some(&ep) = eps.get(rng.below(eps.len().max(1) as u64) as usize) {
                    let now = w.now;
                    let core = &mut w.nodes[i].core;
                    let _ = call(&mut w.storm, || {
                        core.send_echo(ep, IP[1 - i], 1, b"ping", 0, now)
                    });
                }
            }
            _ => {}
        }
        let to = w.now + rng.below(2 * MS);
        w.run_to(to, &ctx);
    }
    // convergence: with the faults off and time to settle, a fresh datagram each way is delivered (ARP converged)
    let ctx = format!("seed {seed} settle");
    w.link.faults = Faults::NONE;
    w.storm = None;
    let t = w.now + 10 * SEC;
    w.run_to(t, &ctx);
    for i in 0..2 {
        let (ep, port) = w.nodes[1 - i]
            .core
            .open_udp(9000 + i as u16, None, false)
            .unwrap();
        w.nodes[1 - i].ports.insert(ep, port);
        let (sep, _) = w.nodes[i].core.open_udp(0, None, false).unwrap();
        w.nodes[i].ports.insert(sep, 0);
        let payload = vec![0xee, i as u8];
        w.sent.insert((i, 9000 + i as u16, payload.clone()));
        let before = w.delivered;
        let now = w.now;
        w.nodes[i]
            .core
            .send_udp(sep, IP[1 - i], 9000 + i as u16, &payload, 0, now)
            .unwrap();
        let t = w.now + 5 * SEC;
        w.run_to(t, &ctx);
        assert!(
            w.delivered > before,
            "{ctx}: a datagram from node {i} was not delivered after the link was clean"
        );
    }
    w.delivered
}

#[test]
fn two_cores_over_a_hostile_link_keep_every_property() {
    let (from, to) = match std::env::var("SEED") {
        Ok(s) => {
            let n: u64 = s.parse().unwrap();
            (n, n + 1)
        }
        Err(_) => (1, 501),
    };
    let mut total = 0;
    for seed in from..to {
        total += run_seed(seed, 150, false);
    }
    if to - from > 100 {
        assert!(
            total > 5_000,
            "the simulation barely delivered anything ({total}): it proves nothing"
        );
    }
}

/// The same storm with allocations refused at random in the core's calls: every property holds, and once the refusals stop a datagram each way
/// is delivered.
#[test]
fn two_cores_with_a_refusing_allocator_keep_every_property() {
    let mut total = 0;
    for seed in 1..301 {
        total += run_seed(seed, 150, true);
    }
    assert!(total > 2_000, "too little was delivered ({total})");
}

#[test]
#[ignore = "tier 2: 20,000 seeds (cargo test --release -- --ignored)"]
fn the_long_simulation() {
    for seed in 1000..21_000 {
        let _ = run_seed(seed, 150, false);
    }
}

// ---- a long fat link (OD411): scaled windows and autotuned buffers fill it ----

mod lfn {
    use crate::common::CoreExt;
    use netcore::*;
    use netsim::{Faults, Link};
    use rngcore::sha256::Sha256;

    /// One link time unit is 80 ns: a byte a unit is 12.5 MB/s, 100 Mbit/s.
    const UNIT: Instant = 80;
    const MS: Instant = 1_000_000;

    #[derive(Default)]
    struct Dev(Vec<Vec<u8>>);
    impl Device for Dev {
        fn tx(&mut self, f: &[u8]) -> bool {
            self.0.push(f.to_vec());
            true
        }
    }

    pub struct Outcome {
        pub sent_sha: [u8; 32],
        pub got_sha: [u8; 32],
        pub got: u64,
        pub elapsed_ns: Instant,
        pub max_in_flight: u32,
        pub a_scale: (u8, u8),
        pub b_scale: (u8, u8),
        pub counters: (u64, u64),
        pub final_bufs: ((usize, usize), (usize, usize)),
    }

    fn host(mac: [u8; 6], ip: [u8; 4]) -> Core {
        let mut core = Core::new(mac);
        core.link(true);
        core.configure(
            Config {
                addr: ip,
                mask: [255, 255, 255, 0],
                gateway: [0; 4],
                dns: [0; 4],
            },
            0,
        );
        core.set_tcp_secret([9; 16]);
        core
    }

    /// `total` bytes from A to B over `rate` bytes per 80 ns and a one-way delay of `delay_ms`, the queue `queue` frames long.
    /// Every want for buffer growth is granted.
    pub fn transfer(total: u64, rate: u64, delay_ms: u64, queue: usize, cfg: TcpConfig) -> Outcome {
        let mut a = host([0x52, 0x54, 0, 0, 0, 1], [10, 0, 2, 15]);
        let mut b = host([0x52, 0x54, 0, 0, 0, 2], [10, 0, 2, 20]);
        let mut link = Link::new(
            1,
            Faults {
                min_delay: delay_ms * MS / UNIT,
                max_delay: delay_ms * MS / UNIT,
                rate,
                queue_limit: queue,
                ..Faults::NONE
            },
        );
        let (mut da, mut db) = (Dev::default(), Dev::default());
        b.tcp_listen_with(None, 80, 16, cfg).unwrap();
        let ca = a.tcp_connect([10, 0, 2, 20], 80, None, cfg, 0).unwrap();
        let mut cb: Option<ConnId> = None;
        let mut now: Instant = 0;
        let (mut written, mut got) = (0u64, 0u64);
        let (mut src_sha, mut dst_sha) = (Sha256::new(), Sha256::new());
        let mut max_in_flight = 0;
        let mut shut = false;
        let mut done_at = None;
        let mut buf = vec![0u8; 256 * 1024];
        for _ in 0..4_000_000 {
            // one instant: run until nothing more happens
            for _ in 0..10_000 {
                let mut progress = false;
                for (to, f) in link.due(now / UNIT) {
                    let (h, _) = if to == 0 { (&mut a, 0) } else { (&mut b, 1) };
                    h.ingress(&f, now);
                    progress = true;
                }
                for (i, (h, d)) in [(&mut a, &mut da), (&mut b, &mut db)]
                    .into_iter()
                    .enumerate()
                {
                    h.egress(d, now, 64);
                    for f in d.0.drain(..) {
                        link.send(i, now / UNIT, &f);
                        progress = true;
                    }
                }
                for ev in b.take_tcp_events() {
                    // (the application takes each connection as it is queued)
                    if let TcpEvent::Queued { listener } = ev {
                        if let Some((conn, _, _)) = b.tcp_accept(listener, &cfg) {
                            cb = Some(conn);
                        }
                    }
                }
                a.take_tcp_events();
                // the application: A writes pattern bytes, B reads them; every want is granted
                let a_up = a
                    .tcp_info(ca)
                    .is_some_and(|i| i.state == nettcp::conn::State::Established);
                if a_up && written < total {
                    let space = a
                        .tcp_send_space(ca)
                        .min((total - written) as usize)
                        .min(buf.len());
                    if space > 0 {
                        for (k, x) in buf[..space].iter_mut().enumerate() {
                            *x = ((written + k as u64).wrapping_mul(2654435761) >> 7) as u8;
                        }
                        let n = a.tcp_write(ca, &buf[..space]);
                        src_sha.update(&buf[..n]);
                        written += n as u64;
                        progress |= n > 0;
                    }
                    if written == total && !shut {
                        a.tcp_shutdown_write(ca);
                        shut = true;
                    }
                }
                if let Some(id) = cb {
                    loop {
                        let n = b.tcp_read(id, &mut buf);
                        if n == 0 {
                            break;
                        }
                        dst_sha.update(&buf[..n]);
                        got += n as u64;
                        progress = true;
                    }
                }
                for (h, label) in [(&mut a, 0), (&mut b, 1)] {
                    for (id, s, r) in h.take_tcp_buffer_wants() {
                        h.tcp_grow(id, s, r);
                        progress = true;
                        let _ = label;
                    }
                }
                if let Some(i) = a.tcp_info(ca) {
                    max_in_flight = max_in_flight.max(i.in_flight);
                }
                if !progress {
                    break;
                }
            }
            if got == total && done_at.is_none() {
                done_at = Some(now);
                break;
            }
            let next = [
                link.next_arrival().map(|u| u * UNIT),
                a.next_deadline(),
                b.next_deadline(),
            ]
            .into_iter()
            .flatten()
            .filter(|&t| t > now)
            .min();
            now = next.unwrap_or(now + MS);
        }
        let info = |h: &Core, id: Option<ConnId>| {
            id.and_then(|i| h.tcp_info(i))
                .map(|i| ((i.snd_wscale, i.rcv_wscale), (i.snd_buf, i.rcv_buf)))
                .unwrap_or(((0, 0), (0, 0)))
        };
        let (ai, bi) = (info(&a, Some(ca)), info(&b, cb));
        Outcome {
            sent_sha: src_sha.finish(),
            got_sha: dst_sha.finish(),
            got,
            elapsed_ns: done_at.unwrap_or(now),
            max_in_flight,
            a_scale: ai.0,
            b_scale: bi.0,
            final_bufs: (ai.1, bi.1),
            counters: (
                a.counters().tcp_wscale_on + b.counters().tcp_wscale_on,
                a.counters().tcp_wscale_clamped + b.counters().tcp_wscale_clamped,
            ),
        }
    }
}

#[test]
fn a_big_window_fills_a_long_fat_link() {
    // 100 Mbit/s, 50 ms round trip, a queue of two bandwidth-delay products (about 825 frames), 32 MiB
    let cfg = netcore::TcpConfig {
        snd_buf: 16 * 1024,
        rcv_buf: 128 * 1024,
        snd_buf_max: 4 << 20,
        rcv_buf_max: 6 << 20,
        ..netcore::TcpConfig::default()
    };
    let total: u64 = 32 << 20;
    let o = lfn::transfer(total, 1, 25, 825, cfg);
    assert_eq!(o.got, total, "everything arrived");
    assert_eq!(o.got_sha, o.sent_sha, "the same bytes");
    assert_eq!(o.a_scale, (7, 7), "both sides scale by 7");
    assert_eq!(o.b_scale, (7, 7));
    assert_eq!(
        o.counters,
        (2, 0),
        "two connections negotiated scaling, none clamped"
    );
    assert!(
        o.max_in_flight > 4 * 65535,
        "the largest bytes in flight were {}",
        o.max_in_flight
    );
    let ideal = total as f64 / 12.5e6;
    let took = o.elapsed_ns as f64 / 1e9;
    eprintln!(
        "took {took:.3} s (ideal {ideal:.3}), in flight {}, bufs {:?}",
        o.max_in_flight, o.final_bufs
    );
    assert!(
        took <= 1.5 * ideal,
        "took {took:.2} s, the ideal is {ideal:.2} s (limit {:.2} s); in flight at most {}; buffers {:?}",
        1.5 * ideal,
        o.max_in_flight,
        o.final_bufs
    );
}

// ---- the frame counts against the queues they count (NLIM4) ----

/// A device that takes as many frames as it is told to for a while, and then none.
struct Trickle {
    room: usize,
    taken: usize,
}
impl Device for Trickle {
    fn tx(&mut self, _frame: &[u8]) -> bool {
        if self.taken >= self.room {
            return false;
        }
        self.taken += 1;
        true
    }
}

/// Random sends, ARP replies and timeouts, closes and `egress` calls on one core with a small frame budget: after every step the running
/// counts say what a scan of every queue says, and no bound is passed.
/// Returns what the run dropped from the queues of neighbours (to show the byte bound was met).
fn frame_counts_seed(seed: u64) -> u64 {
    let mut rng = Rng::new(seed);
    let me = [0x52, 0x54, 0, 0, 0, 1];
    let my_ip = [10, 0, 0, 15];
    let mut core = Core::new(me);
    core.link(true);
    core.configure(
        Config {
            addr: my_ip,
            mask: [255, 255, 240, 0],
            gateway: [10, 0, 0, 1],
            dns: [0; 4],
        },
        0,
    );
    // every third seed is a big one: a budget above one neighbour's byte bound, two hot neighbours and long runs, so that the oldest packets are dropped
    let big = seed.is_multiple_of(3);
    let (budget, hot, steps) = if big {
        (4_000_000, 2, 3000)
    } else {
        (4_000 + rng.below(40_000) as usize, 6, 400)
    };
    core.set_frame_budget(budget);
    let host = |i: u64| [10, 0, 1 + (i / 200) as u8, 1 + (i % 200) as u8];
    let mut eps: Vec<EpId> = Vec::new();
    let mut now: Instant = 0;
    for step in 0..steps {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(12) {
            0 => {
                if let Ok((ep, _)) = core.open_udp(0, None, false) {
                    eps.push(ep);
                }
            }
            1 | 2 => {
                if !eps.is_empty() && !big {
                    let i = rng.below(eps.len() as u64) as usize;
                    core.close(eps.swap_remove(i));
                }
            }
            3..=6 => {
                if !eps.is_empty() {
                    let ep = eps[rng.below(eps.len() as u64) as usize];
                    let len = if big {
                        1200 + rng.below(200) as usize
                    } else {
                        rng.below(1400) as usize
                    };
                    // a few hosts get most of the traffic, some go to ourselves (the loopback queue)
                    let dst = match rng.below(10) {
                        0 => my_ip,
                        1..=6 => host(rng.below(hot)),
                        _ => host(rng.below(300)),
                    };
                    let r = core.send_udp(ep, dst, 9, &vec![5u8; len], step as u32, now);
                    if let Err(e) = r {
                        assert_eq!(e, SendError::NoBuffers, "{ctx}");
                    }
                }
            }
            7 | 8 => {
                // an answer from one of the hosts
                let ip = host(rng.below(300));
                let a = netwire::arp::Arp {
                    op: netwire::arp::OP_REPLY,
                    sha: [0x52, 0x55, ip[0], ip[1], ip[2], ip[3]],
                    spa: ip,
                    tha: me,
                    tpa: my_ip,
                };
                let mut f = vec![0u8; 60];
                netwire::eth::write_header(&mut f, me, a.sha, netwire::eth::ETHERTYPE_ARP).unwrap();
                netwire::arp::write(&mut f[14..], &a).unwrap();
                core.ingress(&f, now);
            }
            9 | 10 => {
                let mut d = Trickle {
                    room: rng.below(30) as usize,
                    taken: 0,
                };
                core.egress(&mut d, now, 1000);
            }
            _ => {
                // time passes: retries, give-ups and expiries
                now += rng.below(if big { 5 } else { 1500 }) * MS;
                core.poll(now);
            }
        }
        if let Err(e) = core.check_frame_bytes() {
            panic!("{ctx}: {e}");
        }
        assert!(
            core.frames_held() <= budget / FRAME_SLOT_BYTES,
            "{ctx}: over the budget"
        );
        assert!(core.tx_queue_len() <= TX_QUEUE_MAX, "{ctx}");
        assert!(core.arp_len() + core.resolving_len() <= NEIGH_MAX, "{ctx}");
        if !big && rng.below(100) == 0 {
            core.link(false);
            core.link(true);
            if let Err(e) = core.check_frame_bytes() {
                panic!("{ctx}: after a link flap: {e}");
            }
            assert_eq!(core.pending_len(), 0, "{ctx}");
        }
    }
    // everything drained or given up: nothing is counted that is not held
    for t in 1..=5 {
        let mut d = Trickle {
            room: usize::MAX,
            taken: 0,
        };
        core.egress(&mut d, now + t * SEC, 10_000);
    }
    core.check_frame_bytes().unwrap();
    assert_eq!(
        core.pending_len(),
        0,
        "seed {seed}: the resolutions gave up"
    );
    core.counters().arp_queue_dropped
}

#[test]
fn the_frame_counts_say_what_the_queues_hold_over_300_random_runs() {
    let mut trimmed = 0;
    for seed in 1..=300 {
        trimmed += frame_counts_seed(seed);
    }
    assert!(
        trimmed > 0,
        "no run met the byte bound of a neighbour's queue: that path is not covered"
    );
}
