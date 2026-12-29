//! NET-SPEC H5 and S9-SPEC H15 (OD411, NLIM1): `netcore` against smoltcp's TCP, the independent peer, over `netsim`. smoltcp
//! negotiates window scaling by its own code (its shift is derived from its receive buffer, 1 MiB here: 5; ours is 7 for
//! 6 MiB), which slirp never does (S9-SPEC 3.2), so this is the only independent check of the scaled windows on the wire.
//!
//! The peer sits at the far end of the link and speaks IP (smoltcp's `medium-ip`); the adapter at that end answers ARP for it
//! and strips or adds the Ethernet header.
mod common;
use common::CoreExt;
use netcore::*;
use netsim::{Faults, Link};
use netwire::{arp, eth, tcp};
use rngcore::sha256::Sha256;
use smoltcp::iface::{Config as IfConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::tcp as stcp;
use smoltcp::time::Instant as SInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::VecDeque;

const MS: Instant = 1_000_000;
const CORE_MAC: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0a];
const PEER_MAC: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0b];
const CORE_IP: [u8; 4] = [10, 0, 2, 15];
const PEER_IP: [u8; 4] = [10, 0, 2, 20];
const PORT: u16 = 80;

/// smoltcp's device: IP packets in a queue each way.
#[derive(Default)]
struct PeerDev {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);
impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}
impl phy::Device for PeerDev {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: SInstant) -> Option<(Rx, Tx<'_>)> {
        let p = self.rx.pop_front()?;
        Some((Rx(p), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: SInstant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1500;
        c
    }
}

#[derive(Default)]
struct CoreDev(Vec<Vec<u8>>);
impl Device for CoreDev {
    fn tx(&mut self, f: &[u8]) -> bool {
        self.0.push(f.to_vec());
        true
    }
}

/// What crossed the link, from the outside: the window scale options of the SYNs, and the bytes in flight each way.
#[derive(Default)]
struct Watch {
    core_syn_ws: Option<u8>,
    peer_syn_ws: Option<u8>,
    /// per direction (0: core to peer, 1: peer to core): highest sequence number sent, highest acknowledged, and the largest gap
    sent: [Option<u32>; 2],
    acked: [Option<u32>; 2],
    max_flight: [u32; 2],
}

impl Watch {
    fn see(&mut self, from_core: bool, ip: &[u8]) {
        let Ok(h) = netwire::ipv4::parse(ip) else {
            return;
        };
        let Ok(t) = tcp::parse(h.payload, h.header.src, h.header.dst) else {
            return;
        };
        if t.has(tcp::SYN) {
            let slot = if from_core {
                &mut self.core_syn_ws
            } else {
                &mut self.peer_syn_ws
            };
            *slot = t.options.window_scale;
        }
        let (d, r) = if from_core { (0, 1) } else { (1, 0) };
        let end = t.seq.wrapping_add(t.seg_len());
        if t.seg_len() > 0 && self.sent[d].is_none_or(|m| nettcp::seq::gt(end, m)) {
            self.sent[d] = Some(end);
        }
        if t.has(tcp::ACK) && self.acked[r].is_none_or(|m| nettcp::seq::gt(t.ack, m)) {
            self.acked[r] = Some(t.ack);
        }
        for d in 0..2 {
            if let (Some(s), Some(a)) = (self.sent[d], self.acked[d]) {
                if nettcp::seq::gt(s, a) {
                    self.max_flight[d] = self.max_flight[d].max(nettcp::seq::dist(a, s));
                }
            }
        }
    }
}

fn pattern(dir: u8, i: u64) -> u8 {
    ((i.wrapping_mul(2654435761) >> 7) as u8) ^ dir.wrapping_mul(0x5b)
}

struct Run {
    core: Core,
    cdev: CoreDev,
    link: Link,
    iface: Interface,
    pdev: PeerDev,
    socks: SocketSet<'static>,
    sock: SocketHandle,
    now: Instant,
    watch: Watch,
}

struct Outcome {
    sha: [[u8; 32]; 2],
    sent_sha: [[u8; 32]; 2],
    got: [u64; 2],
    watch: Watch,
    core_scale: (u8, u8),
    elapsed: Instant,
}

/// Move `total` bytes each way over one connection. With `core_connects` our core opens it, else smoltcp does. `byte_model`:
/// every chunk read is checked against the stream the other side wrote, as it arrives.
fn exchange(total: u64, faults: Faults, seed: u64, core_connects: bool) -> Outcome {
    let cfg = TcpConfig {
        snd_buf: 16 * 1024,
        rcv_buf: 128 * 1024,
        snd_buf_max: 4 << 20,
        rcv_buf_max: 6 << 20,
        ..TcpConfig::default()
    };
    let mut core = Core::new(CORE_MAC);
    core.link(true);
    core.configure(
        Config {
            addr: CORE_IP,
            mask: [255, 255, 255, 0],
            gateway: [0; 4],
            dns: [0; 4],
        },
        0,
    );
    core.set_tcp_secret([5; 16]);
    let mut pdev = PeerDev::default();
    let mut iface = Interface::new(
        IfConfig::new(HardwareAddress::Ip),
        &mut pdev,
        SInstant::from_micros(0),
    );
    iface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::v4(10, 0, 2, 20), 24))
            .unwrap();
    });
    let mut socks = SocketSet::new(vec![]);
    let mut s = stcp::Socket::new(
        stcp::SocketBuffer::new(vec![0u8; 1 << 20]),
        stcp::SocketBuffer::new(vec![0u8; 1 << 20]),
    );
    s.set_congestion_control(stcp::CongestionControl::Reno);
    s.set_ack_delay(None);
    if core_connects {
        s.listen(PORT).unwrap();
    } else {
        s.connect(
            iface.context(),
            (IpAddress::v4(10, 0, 2, 15), PORT),
            49500u16,
        )
        .unwrap();
    }
    let sock = socks.add(s);
    let mut r = Run {
        core,
        cdev: CoreDev::default(),
        link: Link::new(seed, faults),
        iface,
        pdev,
        socks,
        sock,
        now: 0,
        watch: Watch::default(),
    };
    let listener = if core_connects {
        None
    } else {
        let l = r.core.tcp_listen_with(None, PORT, 16, cfg).unwrap();
        Some(l)
    };
    let cid = if core_connects {
        Some(r.core.tcp_connect(PEER_IP, PORT, None, cfg, 0).unwrap())
    } else {
        None
    };
    let mut cid = cid;
    let _ = listener;
    let mut written = [0u64; 2]; // [core to peer, peer to core]
    let mut got = [0u64; 2];
    let mut sha = [Sha256::new(), Sha256::new()];
    let mut sent_sha = [Sha256::new(), Sha256::new()];
    let mut buf = vec![0u8; 128 * 1024];
    let mut shut = [false; 2];
    let mut done_at = None;
    let mut core_scale = (0, 0);
    for _ in 0..3_000_000 {
        for _ in 0..10_000 {
            let mut progress = false;
            // the link delivers
            for (to, f) in r.link.due(r.now) {
                progress = true;
                if to == 0 {
                    r.core.ingress(&f, r.now);
                } else if let Ok(e) = eth::parse(&f) {
                    if e.ethertype == eth::ETHERTYPE_ARP {
                        if let Ok(a) = arp::parse(e.payload) {
                            if a.op == arp::OP_REQUEST && a.tpa == PEER_IP {
                                let reply = arp::Arp {
                                    op: arp::OP_REPLY,
                                    sha: PEER_MAC,
                                    spa: PEER_IP,
                                    tha: a.sha,
                                    tpa: a.spa,
                                };
                                let mut p = [0u8; arp::LEN];
                                arp::write(&mut p, &reply).unwrap();
                                let mut fr = vec![0u8; 60];
                                eth::write_header(&mut fr, a.sha, PEER_MAC, eth::ETHERTYPE_ARP)
                                    .unwrap();
                                fr[eth::HEADER..eth::HEADER + arp::LEN].copy_from_slice(&p);
                                r.link.send(1, r.now, &fr);
                            }
                        }
                    } else if e.ethertype == eth::ETHERTYPE_IPV4 {
                        if let Ok(h) = netwire::ipv4::parse(e.payload) {
                            let total_len = h.header_len + h.payload.len();
                            r.pdev.rx.push_back(e.payload[..total_len].to_vec());
                        }
                    }
                }
            }
            // our core sends
            r.core.egress(&mut r.cdev, r.now, 64);
            for f in r.cdev.0.drain(..) {
                if let Ok(e) = eth::parse(&f) {
                    if e.ethertype == eth::ETHERTYPE_IPV4 {
                        r.watch.see(true, e.payload);
                    }
                }
                r.link.send(0, r.now, &f);
                progress = true;
            }
            for ev in r.core.take_tcp_events() {
                // (the application takes each connection as it is queued)
                if let TcpEvent::Queued { listener } = ev {
                    if let Some((conn, _, _)) = r.core.tcp_accept(listener, &cfg) {
                        cid = Some(conn);
                    }
                }
            }
            // smoltcp runs
            let ts = SInstant::from_micros((r.now / 1000) as i64);
            let polled = r.iface.poll(ts, &mut r.pdev, &mut r.socks);
            progress |= matches!(polled, smoltcp::iface::PollResult::SocketStateChanged);
            for ip in r.pdev.tx.drain(..) {
                r.watch.see(false, &ip);
                let mut fr = vec![0u8; eth::HEADER + ip.len()];
                eth::write_header(&mut fr, CORE_MAC, PEER_MAC, eth::ETHERTYPE_IPV4).unwrap();
                fr[eth::HEADER..].copy_from_slice(&ip);
                r.link.send(1, r.now, &fr);
                progress = true;
            }
            // the applications
            {
                let sk = r.socks.get_mut::<stcp::Socket>(r.sock);
                if sk.may_send() && written[1] < total {
                    let n = ((total - written[1]) as usize).min(buf.len());
                    for (k, x) in buf[..n].iter_mut().enumerate() {
                        *x = pattern(1, written[1] + k as u64);
                    }
                    let took = sk.send_slice(&buf[..n]).unwrap();
                    sent_sha[1].update(&buf[..took]);
                    written[1] += took as u64;
                    progress |= took > 0;
                }
                if written[1] == total && !shut[1] && sk.may_send() {
                    sk.close();
                    shut[1] = true;
                    progress = true;
                }
                while sk.can_recv() {
                    let n = sk.recv_slice(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    for (k, &x) in buf[..n].iter().enumerate() {
                        assert_eq!(
                            x,
                            pattern(0, got[0] + k as u64),
                            "byte model: core to peer, offset {}",
                            got[0] + k as u64
                        );
                    }
                    sha[0].update(&buf[..n]);
                    got[0] += n as u64;
                    progress = true;
                }
            }
            if let Some(id) = cid {
                let info = r.core.tcp_info(id);
                if let Some(i) = info.filter(|i| i.state == nettcp::conn::State::Established) {
                    core_scale = (i.snd_wscale, i.rcv_wscale);
                }
                let up = info.is_some_and(|i| {
                    matches!(
                        i.state,
                        nettcp::conn::State::Established | nettcp::conn::State::CloseWait
                    )
                });
                if up && written[0] < total {
                    let space = r
                        .core
                        .tcp_send_space(id)
                        .min((total - written[0]) as usize)
                        .min(buf.len());
                    for (k, x) in buf[..space].iter_mut().enumerate() {
                        *x = pattern(0, written[0] + k as u64);
                    }
                    let n = r.core.tcp_write(id, &buf[..space]);
                    sent_sha[0].update(&buf[..n]);
                    written[0] += n as u64;
                    progress |= n > 0;
                    if written[0] == total && !shut[0] {
                        r.core.tcp_shutdown_write(id);
                        shut[0] = true;
                    }
                }
                loop {
                    let n = r.core.tcp_read(id, &mut buf);
                    if n == 0 {
                        break;
                    }
                    for (k, &x) in buf[..n].iter().enumerate() {
                        assert_eq!(
                            x,
                            pattern(1, got[1] + k as u64),
                            "byte model: peer to core, offset {}",
                            got[1] + k as u64
                        );
                    }
                    sha[1].update(&buf[..n]);
                    got[1] += n as u64;
                    progress = true;
                }
            }
            for (id, sn, rc) in r.core.take_tcp_buffer_wants() {
                r.core.tcp_grow(id, sn, rc);
                progress = true;
            }
            if !progress {
                break;
            }
        }
        if got == [total, total] && done_at.is_none() {
            done_at = Some(r.now);
            break;
        }
        let ts = SInstant::from_micros((r.now / 1000) as i64);
        let peer_next = r
            .iface
            .poll_at(ts, &r.socks)
            .map(|t| t.total_micros() as u64 * 1000);
        let next = [r.link.next_arrival(), r.core.next_deadline(), peer_next]
            .into_iter()
            .flatten()
            .filter(|&t| t > r.now)
            .min();
        r.now = next.unwrap_or(r.now + MS);
    }
    Outcome {
        sha: [sha[0].clone().finish(), sha[1].clone().finish()],
        sent_sha: [sent_sha[0].clone().finish(), sent_sha[1].clone().finish()],
        got,
        watch: r.watch,
        core_scale,
        elapsed: done_at.unwrap_or(r.now),
    }
}

fn clean() -> Faults {
    Faults {
        min_delay: 10 * MS,
        max_delay: 10 * MS,
        ..Faults::NONE
    }
}

fn check_scaling(o: &Outcome, total: u64) {
    assert_eq!(
        o.got,
        [total, total],
        "every byte arrived both ways (took {} ms)",
        o.elapsed / MS
    );
    assert_eq!(
        o.sha, o.sent_sha,
        "SHA-256 of what arrived equals what was written, both ways"
    );
    // smoltcp offers the shift of its 1 MiB buffer (log2 of the capacity less 16, as its code has it); ours covers 6 MiB
    assert_eq!(o.watch.core_syn_ws, Some(7), "our SYN offers 7");
    let theirs = o.watch.peer_syn_ws.expect("smoltcp offers window scaling");
    assert!(
        theirs > 0,
        "smoltcp's shift for a 1 MiB buffer is above 0, not {theirs}"
    );
    assert_eq!(
        o.core_scale,
        (theirs, 7),
        "our send shift is smoltcp's, our receive shift is ours"
    );
    assert!(
        o.watch.max_flight[0] > 65535 && o.watch.max_flight[1] > 65535,
        "more than 65535 bytes were in flight both ways: {:?}",
        o.watch.max_flight
    );
}

#[test]
fn smoltcp_and_netcore_negotiate_scaling_and_move_8_mib_each_way_with_our_core_connecting() {
    let total = 8 << 20;
    let o = exchange(total, clean(), 1, true);
    check_scaling(&o, total);
}

#[test]
fn smoltcp_and_netcore_negotiate_scaling_and_move_8_mib_each_way_with_smoltcp_connecting() {
    let total = 8 << 20;
    let o = exchange(total, clean(), 2, false);
    check_scaling(&o, total);
}

#[test]
fn a_lossy_reordering_link_still_delivers_a_prefix_of_the_stream_at_every_moment() {
    // the byte model of NET11 is the assertion inside `exchange`: every chunk read equals the stream at its offset
    let total = 1 << 20;
    for seed in [3u64, 4, 5] {
        let faults = Faults {
            loss_pct: 2,
            dup_pct: 1,
            reorder_pct: 3,
            min_delay: 5 * MS,
            max_delay: 12 * MS,
            ..Faults::NONE
        };
        let o = exchange(total, faults, seed, seed % 2 == 0);
        assert_eq!(
            o.got,
            [total, total],
            "seed {seed}: took {} ms",
            o.elapsed / MS
        );
        assert_eq!(o.sha, o.sent_sha, "seed {seed}");
        assert_eq!(o.watch.core_syn_ws, Some(7), "seed {seed}");
    }
}
