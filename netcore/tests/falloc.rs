//! FA12: every operation of the core with each of its allocations refused in turn. In process (`failalloc::sweep`): a refusal leaves the state as it
//! was and every index passes its oracle. In a child process for each (operation, N) (`failalloc::Runner`): an infallible allocation left behind
//! aborts the child and fails the run.
use netcore::*;
use nettcp::conn::State;
use netwire::{eth, tcp as wtcp};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const MAC_A: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0a];
const MAC_B: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0b];
const IP_A: [u8; 4] = [10, 0, 2, 15];
const IP_B: [u8; 4] = [10, 0, 2, 20];
const PORT: u16 = 80;

/// An owner that allocates nothing.
#[derive(Default)]
struct Quiet {
    events: usize,
}
impl EventSink for Quiet {
    fn event(&mut self, _: Event<'_>) {
        self.events += 1;
    }
}
impl Admission for Quiet {
    fn admit(&mut self, _: ListenerId, _: usize, _: Admit) -> bool {
        true
    }
    fn refund(&mut self, _: ListenerId, _: usize) {}
}

#[derive(Default)]
struct Dev(Vec<Vec<u8>>);
impl Device for Dev {
    fn tx(&mut self, f: &[u8]) -> bool {
        self.0.push(f.to_vec());
        true
    }
}

fn host(mac: [u8; 6], ip: [u8; 4]) -> Core {
    let mut c = Core::new(mac);
    c.link_with(true, &mut Quiet::default());
    c.configure(
        Config {
            addr: ip,
            mask: [255, 255, 255, 0],
            gateway: [0; 4],
            dns: [0; 4],
        },
        0,
    );
    c.set_tcp_secret([7; 16]);
    c
}

fn out(c: &mut Core, now: Instant) -> Vec<Vec<u8>> {
    let mut d = Dev::default();
    c.egress_with(&mut d, now, 64, &mut Quiet::default());
    d.0
}

fn deliver(c: &mut Core, frames: &[Vec<u8>], now: Instant) {
    for f in frames {
        c.ingress_with(f, now, &mut Quiet::default());
    }
}

struct World {
    a: Core,
    b: Core,
    now: Instant,
    /// Frames held for the operation to hear.
    frames: Vec<Vec<u8>>,
    ca: ConnId,
    cb: ConnId,
    l: ListenerId,
    ep: EpId,
}

/// Run both until nothing moves.
fn settle(w: &mut World) {
    for _ in 0..40 {
        let x = out(&mut w.a, w.now);
        deliver(&mut w.b, &x, w.now);
        let y = out(&mut w.b, w.now);
        deliver(&mut w.a, &y, w.now);
        w.now += 20 * MS;
    }
}

fn world() -> World {
    let mut b = host(MAC_B, IP_B);
    let l = b.tcp_listen(None, PORT).unwrap();
    World {
        a: host(MAC_A, IP_A),
        b,
        now: 0,
        frames: Vec::new(),
        ca: 0,
        cb: 0,
        l,
        ep: 0,
    }
}

/// The two know each other's hardware address (and the gratuitous ARPs are gone).
fn met(w: &mut World) {
    let (ep, _) = w.a.open_udp(0, None, false).unwrap();
    w.a.send_udp(ep, IP_B, 9, b"hello", 0, w.now).unwrap();
    settle(w);
    w.a.close(ep);
}

/// Buffers that may grow.
fn cfg() -> TcpConfig {
    TcpConfig {
        snd_buf_max: 1 << 20,
        rcv_buf_max: 1 << 20,
        ..TcpConfig::default()
    }
}

fn connected(w: &mut World) {
    met(w);
    w.ca = w.a.tcp_connect(IP_B, PORT, None, cfg(), w.now).unwrap();
    settle(w);
    w.cb = w.b.tcp_accept(w.l, &cfg()).unwrap().0;
    settle(w);
}

const OPS: &[&str] = &[
    "open_udp",
    "open_echo",
    "listen",
    "connect",
    "syn",
    "last_ack",
    "accept",
    "data",
    "out_of_order",
    "tcp_send",
    "grow",
    "release",
    "time_wait",
    "send_udp_resolve",
    "send_udp",
    "send_echo",
    "arp_learn",
    "arp_refresh",
    "unreachable",
    "udp_loopback",
];

fn setup(name: &str) -> World {
    let mut w = world();
    let now = 0;
    match name {
        "open_udp" | "open_echo" | "listen" => {}
        "connect" => met(&mut w),
        "syn" => {
            met(&mut w);
            w.a.tcp_connect(IP_B, PORT, None, TcpConfig::default(), w.now)
                .unwrap();
            w.frames = out(&mut w.a, w.now);
        }
        "last_ack" => {
            met(&mut w);
            w.a.tcp_connect(IP_B, PORT, None, TcpConfig::default(), w.now)
                .unwrap();
            let syn = out(&mut w.a, w.now);
            deliver(&mut w.b, &syn, w.now);
            let synack = out(&mut w.b, w.now);
            deliver(&mut w.a, &synack, w.now);
            w.frames = out(&mut w.a, w.now);
        }
        "accept" => {
            met(&mut w);
            w.a.tcp_connect(IP_B, PORT, None, TcpConfig::default(), w.now)
                .unwrap();
            settle(&mut w);
        }
        "data" => {
            connected(&mut w);
            w.a.tcp_write(w.ca, &[3; 900]);
            w.frames = out(&mut w.a, w.now);
        }
        "out_of_order" => {
            connected(&mut w);
            w.a.tcp_write(w.ca, &[3; 4000]);
            // (the first segment is lost)
            w.frames = out(&mut w.a, w.now).split_off(1);
            assert!(!w.frames.is_empty());
        }
        "tcp_send" => {
            connected(&mut w);
            w.a.tcp_write(w.ca, &[3; 4000]);
        }
        "grow" | "release" => {
            connected(&mut w);
            w.a.tcp_write(w.ca, &[3; 100]);
        }
        "time_wait" => {
            connected(&mut w);
            w.a.tcp_shutdown_write(w.ca);
            settle(&mut w);
            w.b.tcp_shutdown_write(w.cb);
            w.frames = out(&mut w.b, w.now);
        }
        "send_udp_resolve" => w.ep = w.a.open_udp(0, None, false).unwrap().0,
        "send_udp" => {
            met(&mut w);
            w.ep = w.a.open_udp(0, None, false).unwrap().0;
        }
        "send_echo" => {
            met(&mut w);
            w.ep = w.a.open_echo(false).unwrap().0;
        }
        "arp_learn" => {
            w.ep = w.a.open_udp(0, None, false).unwrap().0;
            w.a.send_udp(w.ep, IP_B, 9, b"waits", 1, now).unwrap();
            let req = out(&mut w.a, now);
            deliver(&mut w.b, &req, now);
            w.frames = out(&mut w.b, now);
        }
        "arp_refresh" => {
            met(&mut w);
            let g = netwire::arp::Arp {
                op: netwire::arp::OP_REPLY,
                sha: MAC_B,
                spa: IP_B,
                tha: MAC_A,
                tpa: IP_A,
            };
            let mut f = vec![0u8; 60];
            eth::write_header(&mut f, MAC_A, MAC_B, eth::ETHERTYPE_ARP).unwrap();
            netwire::arp::write(&mut f[14..], &g).unwrap();
            w.frames = vec![f];
        }
        "unreachable" => {
            met(&mut w);
            let ep = w.a.open_udp(0, None, false).unwrap().0;
            w.a.send_udp(ep, IP_B, 4, b"nobody", 0, w.now).unwrap();
            w.frames = out(&mut w.a, w.now);
        }
        "udp_loopback" => {
            w.ep = w.a.open_udp(0, None, false).unwrap().0;
            w.a.open_udp(7000, None, false).unwrap();
        }
        _ => unreachable!("{name}"),
    }
    w
}

/// Everything an operation can change, read without allocating more than the reader's own.
#[derive(PartialEq, Eq, Debug)]
struct Snapshot {
    conns: [usize; 2],
    listeners: usize,
    time_wait: [usize; 2],
    orphans: usize,
    endpoints: [usize; 2],
    neighbours: [(usize, usize, usize); 2],
    held: [usize; 2],
    queued: (usize, usize),
    info: [Option<(State, usize, usize)>; 2],
    charged: [usize; 2],
}

fn snapshot(w: &World) -> Snapshot {
    let both = |f: &dyn Fn(&Core) -> usize| [f(&w.a), f(&w.b)];
    let info = |c: &Core, id| {
        c.tcp_info(id)
            .map(|i| (i.state, i.readable, i.snd_buf + i.rcv_buf))
    };
    Snapshot {
        conns: both(&Core::tcp_conn_count),
        listeners: w.b.tcp_listener_count(),
        time_wait: both(&Core::tcp_time_wait_count),
        orphans: w.a.tcp_orphan_count(),
        endpoints: both(&Core::endpoint_count),
        neighbours: [&w.a, &w.b].map(|c| (c.arp_len(), c.resolving_len(), c.pending_len())),
        held: both(&Core::frames_held),
        queued: (w.b.tcp_queued(w.l), w.b.tcp_half_open(w.l)),
        info: [info(&w.a, w.ca), info(&w.b, w.cb)],
        charged: [w.a.tcp_charged_bytes(w.ca), w.b.tcp_charged_bytes(w.cb)],
    }
}

fn refusals(c: &Core) -> u64 {
    let n = c.counters();
    n.tcp_no_memory + n.arp_no_memory + n.frame_budget_drops
}

/// The operation: `Err` when it says, by its result or its counters, that it was refused room.
fn op(name: &str, w: &mut World) -> Result<(), ()> {
    let mut q = Quiet::default();
    let now = w.now;
    let before = (refusals(&w.a), refusals(&w.b));
    let r = match name {
        "open_udp" => w.a.open_udp(0, None, false).map(drop).map_err(drop),
        "open_echo" => w.a.open_echo(false).map(drop).map_err(drop),
        "listen" => w.b.tcp_listen(None, 90).map(drop).map_err(drop),
        "connect" => {
            w.a.tcp_connect(IP_B, PORT, None, TcpConfig::default(), now)
                .map(drop)
                .map_err(drop)
        }
        "syn" | "last_ack" | "data" | "out_of_order" | "unreachable" => {
            for f in &w.frames {
                w.b.ingress_with(f, now, &mut q);
            }
            Ok(())
        }
        "arp_learn" | "arp_refresh" | "time_wait" => {
            for f in &w.frames {
                w.a.ingress_with(f, now, &mut q);
            }
            Ok(())
        }
        "accept" => {
            w.b.tcp_accept(w.l, &TcpConfig::default())
                .map(drop)
                .ok_or(())
        }
        "tcp_send" => {
            let mut sink = Null;
            w.a.egress_with(&mut sink, now, 64, &mut q);
            Ok(())
        }
        "grow" => {
            let cur = w.a.tcp_info(w.ca).unwrap();
            let added = w.a.tcp_grow(w.ca, cur.snd_buf * 4, cur.rcv_buf * 4);
            if added.0 == 0 {
                Err(())
            } else {
                Ok(())
            }
        }
        "release" => {
            w.a.tcp_release(w.ca, now);
            Ok(())
        }
        "send_udp_resolve" | "send_udp" => {
            w.a.send_udp(w.ep, IP_B, 9, b"datagram", 7, now)
                .map_err(drop)
        }
        "send_echo" => w.a.send_echo(w.ep, IP_B, 1, b"ping", 7, now).map_err(drop),
        "udp_loopback" => {
            w.a.send_udp(w.ep, IP_A, 7000, b"to myself", 7, now)
                .map_err(drop)
        }
        _ => unreachable!("{name}"),
    };
    // (a call that answers says so itself: a frame that could not be built after it, an ARP request that is asked again, is no refusal of it)
    let heard = matches!(
        name,
        "syn" | "last_ack" | "arp_learn" | "arp_refresh" | "time_wait"
    );
    if heard && (refusals(&w.a), refusals(&w.b)) != before {
        return Err(());
    }
    r
}

/// A device that keeps nothing.
struct Null;
impl Device for Null {
    fn tx(&mut self, _: &[u8]) -> bool {
        true
    }
}

fn oracles(w: &World) {
    for c in [&w.a, &w.b] {
        c.check_frame_bytes().unwrap();
        c.tcp_check_indices().unwrap();
    }
}

/// Operations that go on past a refusal of part of their work (a segment is sent again, a learnt address is asked for again, a connection whose
/// record cannot be kept closes at once), so a refusal is not "nothing happened".
fn all_or_nothing(name: &str) -> bool {
    !matches!(name, "tcp_send" | "time_wait" | "arp_learn" | "unreachable")
}

#[test]
fn every_operation_refuses_cleanly_at_every_allocation() {
    for &name in OPS {
        let mut refused = 0;
        let stats = failalloc::sweep(
            || setup(name),
            |w| {
                let r = op(name, w);
                failalloc::disarm();
                oracles(w);
                r
            },
            snapshot,
            |n, before, after, _| {
                refused += 1;
                if all_or_nothing(name) {
                    assert_eq!(before, after, "{name}: allocation {n}");
                }
            },
        );
        eprintln!(
            "{name}: {} points, {} refusals",
            stats.points, stats.refusals
        );
    }
}

#[test]
fn child_entry() {
    let Some(spec) = failalloc::child_spec() else {
        return;
    };
    let mut w = setup(&spec.name);
    failalloc::start(spec.n);
    failalloc::set_persist(spec.persist);
    failalloc::arm();
    let _ = op(&spec.name, &mut w);
    failalloc::disarm();
    failalloc::report_count();
    oracles(&w);
}

#[test]
fn no_operation_has_an_infallible_allocation() {
    let report = failalloc::Runner::from_env("child_entry")
        .site_crates(&["netcore::", "nettcp::", "falloc::"])
        .run(OPS);
    assert!(report.findings.is_empty(), "{:#?}", report.findings);
}

/// The bench (FA12): a TCP segment goes from the connection to the wire with no heap allocation and one copy of its bytes into its frame slot.
/// Before: three heap buffers per segment (`to_vec`, the IP packet, the frame).
#[test]
fn a_segment_is_built_once_in_its_slot() {
    for resolved in [true, false] {
        let mut w = world();
        connected(&mut w);
        assert!(w.a.reserve_frames(1 << 20).unwrap() > 0);
        if !resolved {
            // (the neighbour has expired: the segments wait in their slots for ARP, and move to the transmit queue without a copy)
            w.now += 120 * SEC;
        }
        assert_eq!(w.a.tcp_write(w.ca, &[9; 4096]), 4096);
        let built = w.a.frames_built();
        let mut wire = Count::default();
        failalloc::start(0);
        failalloc::arm();
        let now = w.now;
        w.a.egress_with(&mut wire, now, 64, &mut Quiet::default());
        let allocs = failalloc::disarm();
        if !resolved {
            assert_eq!(wire.tcp, 0);
            let request = out(&mut w.b, now);
            assert!(request.is_empty());
            let reply = netwire::arp::Arp {
                op: netwire::arp::OP_REPLY,
                sha: MAC_B,
                spa: IP_B,
                tha: MAC_A,
                tpa: IP_A,
            };
            let mut f = [0u8; 60];
            eth::write_header(&mut f, MAC_A, MAC_B, eth::ETHERTYPE_ARP).unwrap();
            netwire::arp::write(&mut f[14..], &reply).unwrap();
            w.a.ingress_with(&f, now, &mut Quiet::default());
            w.a.egress_with(&mut wire, now, 64, &mut Quiet::default());
        }
        let built = w.a.frames_built() - built;
        assert!(wire.tcp >= 2, "{} segments", wire.tcp);
        // (an ARP request is built too, when the neighbour is unknown)
        assert_eq!(built, wire.tcp + wire.other, "one build for each frame");
        if resolved {
            assert_eq!(allocs, 0, "no heap work on the send path");
        }
    }
}

#[derive(Default)]
struct Count {
    tcp: u64,
    other: u64,
}
impl Device for Count {
    fn tx(&mut self, f: &[u8]) -> bool {
        let ip = netwire::ipv4::parse(&f[14..]);
        match ip {
            Ok(p) if wtcp::parse(p.payload, p.header.src, p.header.dst).is_ok() => self.tcp += 1,
            _ => self.other += 1,
        }
        true
    }
}
