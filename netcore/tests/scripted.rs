//! H4 of NET-SPEC 12.1: scripted packet tests. Exact frames in, exact frames and events out, with a controlled clock.
mod common;
use common::{CoreExt, Event};
use netcore::*;
use netwire::{arp, eth, icmp, ipv4, udp, BROADCAST_IP, BROADCAST_MAC};

const ME: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const GW_MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 2];
const PEER_MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 20];
const MY_IP: [u8; 4] = [10, 0, 2, 15];
const GW: [u8; 4] = [10, 0, 2, 2];
const PEER: [u8; 4] = [10, 0, 2, 20];
const FAR: [u8; 4] = [93, 184, 216, 34];

fn cfg() -> Config {
    Config {
        addr: MY_IP,
        mask: [255, 255, 255, 0],
        gateway: GW,
        dns: [10, 0, 2, 3],
    }
}

#[derive(Default)]
struct Dev {
    sent: Vec<Vec<u8>>,
    full: bool,
}
impl Device for Dev {
    fn tx(&mut self, f: &[u8]) -> bool {
        if self.full {
            return false;
        }
        self.sent.push(f.to_vec());
        true
    }
}

fn up() -> Core {
    let mut c = Core::new(ME);
    c.link(true);
    c.configure(cfg(), 0);
    let mut d = Dev::default();
    c.egress(&mut d, 0, 100); // the gratuitous ARP
    c
}

fn drain(c: &mut Core, now: Instant) -> Vec<Vec<u8>> {
    let mut d = Dev::default();
    let (_, ev) = c.egress(&mut d, now, 1000);
    assert!(ev.iter().all(|e| matches!(e, Event::Notice { .. })));
    d.sent
}

fn ip_frame(dst_mac: [u8; 6], src_mac: [u8; 6], h: ipv4::Header, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; 14 + 20 + payload.len()];
    eth::write_header(&mut f, dst_mac, src_mac, eth::ETHERTYPE_IPV4).unwrap();
    ipv4::write_header(&mut f[14..], &h, payload.len()).unwrap();
    f[34..].copy_from_slice(payload);
    f
}

fn hdr(src: [u8; 4], dst: [u8; 4], proto: u8) -> ipv4::Header {
    ipv4::Header {
        tos: 0,
        id: 9,
        flags_frag: 0,
        ttl: 64,
        proto,
        src,
        dst,
    }
}

fn udp_frame(src: [u8; 4], dst: [u8; 4], sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let mut u = vec![0u8; 8 + payload.len()];
    let n = udp::write(&mut u, src, dst, sport, dport, payload).unwrap();
    u.truncate(n);
    ip_frame(ME, PEER_MAC, hdr(src, dst, 17), &u)
}

fn echo_frame(src: [u8; 4], dst: [u8; 4], reply: bool, id: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut m = vec![0u8; 8 + data.len()];
    let n = icmp::write_echo(&mut m, reply, id, seq, data).unwrap();
    m.truncate(n);
    ip_frame(ME, PEER_MAC, hdr(src, dst, 1), &m)
}

fn arp_frame(dst: [u8; 6], a: arp::Arp) -> Vec<u8> {
    let mut f = vec![0u8; 60];
    eth::write_header(&mut f, dst, a.sha, eth::ETHERTYPE_ARP).unwrap();
    arp::write(&mut f[14..], &a).unwrap();
    f
}

fn parse_ip(f: &[u8]) -> (eth::Eth<'_>, ipv4::Ipv4<'_>) {
    let e = eth::parse(f).unwrap();
    assert_eq!(e.ethertype, eth::ETHERTYPE_IPV4);
    (e, ipv4::parse(e.payload).unwrap())
}

// ---- ARP ----

#[test]
fn an_arp_request_for_us_is_answered_and_the_asker_learned() {
    let mut c = up();
    let req = arp::Arp {
        op: 1,
        sha: PEER_MAC,
        spa: PEER,
        tha: [0; 6],
        tpa: MY_IP,
    };
    assert!(c.ingress(&arp_frame(BROADCAST_MAC, req), 0).is_empty());
    let out = drain(&mut c, 0);
    assert_eq!(out.len(), 1);
    let e = eth::parse(&out[0]).unwrap();
    assert_eq!(
        (e.dst, e.src, e.ethertype),
        (PEER_MAC, ME, eth::ETHERTYPE_ARP)
    );
    let r = arp::parse(e.payload).unwrap();
    assert_eq!(
        r,
        arp::Arp {
            op: 2,
            sha: ME,
            spa: MY_IP,
            tha: PEER_MAC,
            tpa: PEER
        }
    );
    assert_eq!(out[0].len(), 60, "padded to the Ethernet minimum");
    assert_eq!(c.arp_len(), 1, "the requester was learned");
    // a request for someone else is ignored (but nothing counts it as an error)
    let other = arp::Arp {
        op: 1,
        sha: PEER_MAC,
        spa: PEER,
        tha: [0; 6],
        tpa: [10, 0, 2, 77],
    };
    c.ingress(&arp_frame(BROADCAST_MAC, other), 0);
    assert!(drain(&mut c, 0).is_empty());
}

#[test]
fn a_gratuitous_arp_announces_a_new_address_once() {
    let mut c = Core::new(ME);
    c.link(true);
    c.configure(cfg(), 0);
    let out = drain(&mut c, 0);
    assert_eq!(out.len(), 1);
    let a = arp::parse(eth::parse(&out[0]).unwrap().payload).unwrap();
    assert_eq!((a.op, a.spa, a.tpa, a.sha), (1, MY_IP, MY_IP, ME));
    c.configure(cfg(), 1); // the same configuration again: nothing new to announce
    assert!(drain(&mut c, 1).is_empty());
}

#[test]
fn an_arp_reply_is_learned_and_a_waiting_send_goes_out() {
    let mut c = up();
    let (ep, port) = c.open_udp(0, None, false).unwrap();
    assert!((49152..=65535).contains(&port));
    c.send_udp(ep, PEER, 7777, b"hello", 5, 0).unwrap();
    let out = drain(&mut c, 0);
    assert_eq!(out.len(), 1, "only the ARP request: the datagram waits");
    let req = arp::parse(eth::parse(&out[0]).unwrap().payload).unwrap();
    assert_eq!((req.op, req.tpa, req.spa), (1, PEER, MY_IP));
    assert_eq!(c.pending_len(), 1);
    let reply = arp::Arp {
        op: 2,
        sha: PEER_MAC,
        spa: PEER,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, reply), 10);
    let out = drain(&mut c, 10);
    assert_eq!(out.len(), 1);
    let (e, ip) = parse_ip(&out[0]);
    assert_eq!(
        (e.dst, ip.header.dst, ip.header.src, ip.header.ttl),
        (PEER_MAC, PEER, MY_IP, 64)
    );
    let u = udp::parse(ip.payload, MY_IP, PEER).unwrap();
    assert_eq!(
        (u.src_port, u.dst_port, u.payload),
        (port, 7777, &b"hello"[..])
    );
    assert_eq!(c.pending_len(), 0);
    // the cache is used from now on: no new ARP request
    c.send_udp(ep, PEER, 7777, b"again", 6, 20).unwrap();
    assert_eq!(drain(&mut c, 20).len(), 1);
    assert_eq!(c.counters().arp_requests_sent, 1);
}

#[test]
fn three_unanswered_arp_requests_end_in_noroute() {
    let mut c = up();
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    c.send_udp(ep, PEER, 9, b"x", 77, 0).unwrap();
    assert_eq!(drain(&mut c, 0).len(), 1, "request 1 at once");
    assert_eq!(c.next_deadline(), Some(SEC));
    assert_eq!(
        drain(&mut c, SEC / 2).len(),
        0,
        "nothing before the retry time"
    );
    assert_eq!(drain(&mut c, SEC).len(), 1, "request 2 at 1 s");
    assert_eq!(drain(&mut c, 2 * SEC).len(), 1, "request 3 at 2 s");
    let mut d = Dev::default();
    let (_, ev) = c.egress(&mut d, 3 * SEC, 10);
    assert!(d.sent.is_empty(), "no fourth request");
    assert_eq!(
        ev,
        vec![Event::Notice {
            ep,
            code: notice::SEND_FAILED,
            cookie: 77,
            detail: status::NO_ROUTE as u32
        }],
        "the cookie-tagged send reports NoRoute"
    );
    assert_eq!(c.counters().arp_requests_sent, 3, "exactly three requests");
    assert_eq!(c.pending_len(), 0);
    assert_eq!(c.next_deadline(), None);
}

// ---- the neighbour table and the frame queues at Linux's figures (NLIM4) ----

/// The same machine on a /20: 4,096 addresses on the link, so a table of 1,024 neighbours fits on it.
fn up20() -> Core {
    let mut c = Core::new(ME);
    c.link(true);
    c.configure(
        Config {
            addr: MY_IP,
            mask: [255, 255, 240, 0],
            gateway: GW,
            dns: [10, 0, 2, 3],
        },
        0,
    );
    c.egress(&mut Dev::default(), 0, 100);
    c
}

/// The address of the `i`th neighbour of the /20: 10.0.4.1 upward, clear of ours, the gateway's and the peer's (i below 2,500).
fn host(i: usize) -> [u8; 4] {
    [10, 0, 4 + (i / 250) as u8, 1 + (i % 250) as u8]
}

fn mac_of(ip: [u8; 4]) -> [u8; 6] {
    [0x52, 0x55, ip[0], ip[1], ip[2], ip[3]]
}

fn learn_host(c: &mut Core, ip: [u8; 4], now: Instant) {
    let a = arp::Arp {
        op: 2,
        sha: mac_of(ip),
        spa: ip,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, a), now);
}

#[test]
fn the_neighbour_table_holds_1024_and_evicts_the_soonest_to_expire() {
    assert_eq!(NEIGH_MAX, 1024);
    let mut c = up20();
    for i in 0..NEIGH_MAX {
        learn_host(&mut c, host(i), i as u64 * MS); // a millisecond apart: host(0) expires first
    }
    assert_eq!(c.arp_len(), NEIGH_MAX, "all 1,024 are held");
    assert_eq!(c.counters().arp_evictions, 0);
    learn_host(&mut c, host(NEIGH_MAX), 2000 * MS);
    assert_eq!(c.arp_len(), NEIGH_MAX, "never above the bound");
    assert_eq!(c.counters().arp_evictions, 1);
    let table: Vec<_> = c.arp_table(2000 * MS).collect();
    assert_eq!(table.len(), NEIGH_MAX);
    assert!(
        !table.iter().any(|e| e.0 == host(0)),
        "the entry closest to expiry was the one evicted"
    );
    assert!(table.iter().any(|e| e.0 == host(1)) && table.iter().any(|e| e.0 == host(NEIGH_MAX)));
    c.check_frame_bytes().unwrap();
}

#[test]
fn an_unresolved_neighbour_queues_212992_bytes_and_drops_the_oldest() {
    assert_eq!(UNRES_QLEN_BYTES, 212_992);
    let mut c = up();
    let (ep, port) = c.open_udp(0, None, false).unwrap();
    // each waiting packet holds a whole slot, whatever its length: the bound is on the slots' bytes
    let fit = UNRES_QLEN_BYTES / FRAME_SLOT_BYTES;
    assert_eq!(fit, 137);
    for i in 0..300u16 {
        let mut payload = vec![7u8; 1000];
        payload[..2].copy_from_slice(&i.to_be_bytes());
        c.send_udp(ep, PEER, 9, &payload, u32::from(i), 0).unwrap();
    }
    assert_eq!(c.pending_len(), fit, "as many as fit in the byte bound");
    assert_eq!(c.counters().arp_queue_dropped, (300 - fit) as u64);
    c.check_frame_bytes().unwrap();
    // answered: the newest `fit` go out, in order, and nothing is left over
    let reply = arp::Arp {
        op: 2,
        sha: PEER_MAC,
        spa: PEER,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, reply), 1);
    let out = drain(&mut c, 1);
    let sent: Vec<u16> = out
        .iter()
        .filter(|f| eth::parse(f).unwrap().ethertype == eth::ETHERTYPE_IPV4)
        .map(|f| {
            let (_, ip) = parse_ip(f);
            let u = udp::parse(ip.payload, MY_IP, PEER).unwrap();
            assert_eq!(u.src_port, port);
            u16::from_be_bytes([u.payload[0], u.payload[1]])
        })
        .collect();
    assert_eq!(sent, (300 - fit as u16..300).collect::<Vec<_>>());
    assert_eq!(c.pending_len(), 0);
    assert_eq!(c.frames_held(), 0);
    c.check_frame_bytes().unwrap();
}

#[test]
fn one_neighbour_that_does_not_answer_cannot_take_the_whole_slab() {
    let mut c = up();
    c.set_frame_budget(400 * FRAME_SLOT_BYTES);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    for i in 0..1000u32 {
        c.send_udp(ep, PEER, 9, b"x", i, 0).unwrap();
    }
    assert_eq!(c.pending_len(), UNRES_QLEN_BYTES / FRAME_SLOT_BYTES);
    assert_eq!(c.frames_held(), c.pending_len() + 1, "and its ARP request");
    let (_, port) = c.open_udp(0, None, false).unwrap();
    c.send_udp(ep, MY_IP, port, b"me", 0, 0).unwrap();
    c.check_frame_bytes().unwrap();
}

#[test]
fn a_table_full_of_resolving_entries_refuses_a_new_one() {
    let mut c = up20();
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    for i in 0..NEIGH_MAX {
        c.send_udp(ep, host(i), 9, b"x", i as u32, 0).unwrap();
        if i % 256 == 255 {
            drain(&mut c, 0); // (the requests leave: the transmit queue is not what this checks)
        }
    }
    assert_eq!(c.pending_len(), NEIGH_MAX);
    assert_eq!(c.counters().arp_table_full, 0);
    let before = c.frames_held();
    assert_eq!(
        c.send_udp(ep, host(NEIGH_MAX), 9, b"x", 0, 0),
        Err(SendError::NoBuffers),
        "a plain refusal"
    );
    assert_eq!(c.counters().arp_table_full, 1);
    assert_eq!(c.pending_len(), NEIGH_MAX, "its packet was not kept");
    assert_eq!(c.frames_held(), before);
    // a neighbour already being resolved still takes packets
    c.send_udp(ep, host(5), 9, b"y", 0, 0).unwrap();
    assert_eq!(c.pending_len(), NEIGH_MAX + 1);
    // an answer turns a resolving entry into a resolved one: the count of neighbours stays
    learn_host(&mut c, host(7), SEC / 2);
    assert_eq!(c.arp_len(), 1);
    assert_eq!(c.pending_len(), NEIGH_MAX);
    // (and the table is full of resolving ones still: a stranger's answer is not kept)
    learn_host(&mut c, host(NEIGH_MAX + 1), SEC / 2);
    assert_eq!(c.arp_len(), 1);
    // the others give up after three requests (at 3 s): room has come back, and a new one resolves
    for t in [SEC, 2 * SEC, 3 * SEC] {
        drain(&mut c, t);
    }
    assert_eq!(c.pending_len(), 0);
    c.send_udp(ep, host(NEIGH_MAX), 9, b"x", 0, 3 * SEC)
        .unwrap();
    assert_eq!(c.pending_len(), 1);
    c.check_frame_bytes().unwrap();
}

#[test]
fn the_tx_queue_holds_1000_frames() {
    assert_eq!(TX_QUEUE_MAX, 1000);
    let mut c = up();
    learn_host(&mut c, PEER, 0);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    for i in 0..1100u32 {
        c.send_udp(ep, PEER, 9, &[1; 100], i, 0).unwrap();
    }
    assert_eq!(c.tx_queue_len(), 1000);
    assert_eq!(c.counters().tx_queue_full, 100);
    assert_eq!(c.frames_held(), 1000);
    c.check_frame_bytes().unwrap();
    let mut d = Dev::default();
    c.egress(&mut d, 0, 2000);
    assert_eq!(d.sent.len(), 1000);
    assert_eq!(c.frames_held(), 0);
}

#[test]
fn the_frame_budget_drops_and_counts() {
    let mut c = up();
    learn_host(&mut c, PEER, 0);
    // every frame held takes one slot, whatever its length: nine slots
    c.set_frame_budget(9 * FRAME_SLOT_BYTES);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    for i in 0..12u32 {
        let r = c.send_udp(ep, PEER, 9, &[1; 1000], i, 0);
        // (a send with a cookie is told: netd turns it into `SendFailed`)
        assert_eq!(
            r,
            if i < 9 {
                Ok(())
            } else {
                Err(SendError::NoBuffers)
            }
        );
    }
    assert_eq!(c.tx_queue_len(), 9);
    assert_eq!(c.counters().frame_budget_drops, 3);
    assert_eq!(c.frames_held(), 9);
    c.check_frame_bytes().unwrap();
    // nor does a neighbour being resolved get one
    let far = [10, 0, 2, 90];
    assert_eq!(
        c.send_udp(ep, far, 9, &[2; 100], 0, 0),
        Err(SendError::NoBuffers)
    );
    assert_eq!((c.pending_len(), c.resolving_len()), (0, 0));
    // frames leave: the slots come back
    let mut d = Dev::default();
    c.egress(&mut d, 0, 100);
    assert_eq!(d.sent.len(), 9);
    assert_eq!(c.frames_held(), 0);
    let dropped = c.counters().frame_budget_drops;
    c.send_udp(ep, far, 9, &[2; 100], 0, 1).unwrap();
    assert_eq!(c.frames_held(), 2, "the packet and its ARP request");
    assert_eq!(c.counters().frame_budget_drops, dropped, "room again");
    c.check_frame_bytes().unwrap();
}

/// D38 (option (c)): slots are set aside for the transmit ring (128) and the two loopback queues (128 each) that the queues of packets waiting
/// for a neighbour may not take, so neighbours that never answer cannot hold the whole slab.
#[test]
fn silent_neighbours_leave_slots_for_the_wire_and_loopback() {
    let slots = 1470;
    let mut c = up();
    learn_host(&mut c, PEER, 0);
    c.set_frame_budget(slots * FRAME_SLOT_BYTES);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    let (_, port) = c.open_udp(0, None, false).unwrap();
    // eleven silent neighbours, each sent more than its queue holds
    let per = UNRES_QLEN_BYTES / FRAME_SLOT_BYTES;
    for n in 0..11u8 {
        for i in 0..per as u32 + 10 {
            let _ = c.send_udp(ep, [10, 0, 2, 100 + n], 9, &[7; 100], i, 0);
        }
    }
    assert_eq!(c.pending_len(), slots - 384, "their share and no more");
    assert!(c.counters().frame_budget_drops > 0);
    let dropped = c.counters().frame_budget_drops;
    // the set-aside is there for the others: a resolved neighbour, and both loopback addresses
    let queued = c.tx_queue_len();
    assert_eq!(c.send_udp(ep, PEER, 9, b"wire", 0, 0), Ok(()));
    assert_eq!(c.tx_queue_len(), queued + 1);
    assert_eq!(c.send_udp(ep, MY_IP, port, b"own", 0, 0), Ok(()));
    assert_eq!(c.send_udp(ep, [127, 0, 0, 1], port, b"lo", 0, 0), Ok(()));
    assert_eq!(c.counters().frame_budget_drops, dropped);
    // while the share is full: a neighbour being resolved with room in its queue gets nothing more, and a new one gets no entry
    assert_eq!(c.resolving_len(), 8);
    for n in [107u8, 110] {
        assert_eq!(
            c.send_udp(ep, [10, 0, 2, n], 9, b"x", 0, 0),
            Err(SendError::NoBuffers)
        );
    }
    assert_eq!(c.resolving_len(), 8);
    // a queue at its own bound still drops its oldest and takes the new packet
    let (pending, oldest) = (c.pending_len(), c.counters().arp_queue_dropped);
    assert_eq!(c.send_udp(ep, [10, 0, 2, 100], 9, b"x", 0, 0), Ok(()));
    assert_eq!(c.counters().arp_queue_dropped, oldest + 1);
    assert_eq!(c.pending_len(), pending);
    c.check_frame_bytes().unwrap();
}

/// D38: the set-aside is never more than half the slab, so that a small slab still queues for neighbours: a whole neighbour queue from
/// twice its size up, and something on any slab.
#[test]
fn a_small_slab_keeps_half_for_the_neighbours() {
    let per = UNRES_QLEN_BYTES / FRAME_SLOT_BYTES;
    for (slots, share) in [
        (1, 1),
        (2, 1),
        (25, 13),
        (2 * per, per),
        (768, 384),
        (769, 385),
    ] {
        let mut c = up();
        c.set_frame_budget(slots * FRAME_SLOT_BYTES);
        let (ep, _) = c.open_udp(0, None, false).unwrap();
        for n in 0..10u8 {
            for i in 0..per as u32 {
                let _ = c.send_udp(ep, [10, 0, 2, 100 + n], 9, &[7; 100], i, 0);
                // (the ARP requests leave: only the waiting packets are counted here)
                drain(&mut c, 0);
            }
        }
        assert_eq!(c.pending_len(), share, "{slots} slots");
        c.check_frame_bytes().unwrap();
    }
}

#[test]
fn a_lookup_examines_one_entry() {
    let mut c = up20();
    for i in 0..NEIGH_MAX {
        learn_host(&mut c, host(i), i as u64 * MS);
    }
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    let before = c.neigh_visits();
    for i in 0..1000usize {
        c.send_udp(ep, host(i), 9, b"z", 0, 2 * SEC).unwrap();
        c.egress(&mut Dev::default(), 2 * SEC, 10);
    }
    let visits = c.neigh_visits() - before;
    assert!(
        visits <= 1000 + 1000,
        "1,000 lookups among 1,024 entries examined {visits}: one each, and the expired ones (none here)"
    );
    // (for the same lookups with a table a sixteenth the size, the same)
    let mut small = up20();
    for i in 0..64 {
        learn_host(&mut small, host(i), i as u64 * MS);
    }
    let (sep, _) = small.open_udp(0, None, false).unwrap();
    let before = small.neigh_visits();
    for i in 0..1000usize {
        small
            .send_udp(sep, host(i % 64), 9, b"z", 0, 2 * SEC)
            .unwrap();
        small.egress(&mut Dev::default(), 2 * SEC, 10);
    }
    assert_eq!(small.neigh_visits() - before, visits, "as at 1,024 entries");
}

/// Close endpoint B (one packet each to `n` neighbours, and 50 of A's to each); returns what the close read, and checks what it left.
fn close_reads(neighbours: usize) -> (u64, u64) {
    let mut c = up20();
    let (a, _) = c.open_udp(0, None, false).unwrap();
    let (b, _) = c.open_udp(0, None, false).unwrap();
    for n in 0..neighbours {
        for k in 0..50u8 {
            c.send_udp(a, host(n), 9, &[k, (n % 250) as u8], 1, 0)
                .unwrap();
        }
        c.send_udp(b, host(n), 9, b"b", 2, 0).unwrap();
        if n % 200 == 199 {
            c.egress(&mut Dev::default(), 0, 1000); // (the ARP requests leave)
        }
    }
    assert_eq!(c.pending_len(), 51 * neighbours);
    let frames_before = c.frames_held();
    let visits = c.neigh_visits();
    c.close(b);
    let read = c.neigh_visits() - visits;
    assert_eq!(c.pending_len(), 50 * neighbours, "only B's packets went");
    assert_eq!(
        frames_before - c.frames_held(),
        neighbours,
        "exactly B's slots came free"
    );
    c.check_frame_bytes().unwrap();
    // every A packet is still queued, in order: an answer sends them oldest first
    learn_host(&mut c, host(0), SEC / 2);
    let out = drain(&mut c, SEC / 2);
    let firsts: Vec<u8> = out
        .iter()
        .filter(|f| eth::parse(f).unwrap().ethertype == eth::ETHERTYPE_IPV4)
        .map(|f| {
            let (_, ip) = parse_ip(f);
            udp::parse(ip.payload, MY_IP, host(0)).unwrap().payload[0]
        })
        .collect();
    assert_eq!(firsts, (0..50u8).collect::<Vec<_>>());
    (read, neighbours as u64)
}

#[test]
fn closing_an_endpoint_reads_only_its_packets() {
    let (few, n_few) = close_reads(10);
    let (many, n_many) = close_reads(1000);
    assert!(few > 0, "the counter counts");
    assert!(few <= 2 * n_few, "{few} reads for {n_few} packets");
    assert!(many <= 2 * n_many, "{many} reads for {n_many} packets");
}

#[test]
fn an_entry_expires_after_sixty_seconds_without_confirmation() {
    let mut c = up();
    let a = arp::Arp {
        op: 2,
        sha: PEER_MAC,
        spa: PEER,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, a), 0);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    c.send_udp(ep, PEER, 9, b"x", 0, 59 * SEC).unwrap();
    assert_eq!(c.counters().arp_requests_sent, 0, "still cached at 59 s");
    c.send_udp(ep, PEER, 9, b"x", 0, 61 * SEC).unwrap();
    assert_eq!(
        c.counters().arp_requests_sent,
        1,
        "gone at 61 s: resolved again"
    );
}

#[test]
fn only_our_subnet_and_unicast_senders_are_learned() {
    let mut c = up();
    let far = arp::Arp {
        op: 2,
        sha: PEER_MAC,
        spa: FAR,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, far), 0);
    let multi = arp::Arp {
        op: 2,
        sha: [0x01, 0, 0x5e, 0, 0, 1],
        spa: PEER,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, multi), 0);
    let bcast = arp::Arp {
        op: 2,
        sha: PEER_MAC,
        spa: [10, 0, 2, 255],
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, bcast), 0);
    assert_eq!(c.arp_len(), 0);
}

// ---- ICMP echo ----

#[test]
fn an_echo_request_is_answered_with_the_same_data() {
    let mut c = up();
    let data: Vec<u8> = (0..100u8).collect();
    c.ingress(&echo_frame(PEER, MY_IP, false, 0x1234, 7, &data), 0);
    let out = drain(&mut c, 0);
    assert_eq!(out.len(), 1);
    let (e, ip) = parse_ip(&out[0]);
    assert_eq!(
        (
            e.dst,
            ip.header.src,
            ip.header.dst,
            ip.header.ttl,
            ip.header.proto
        ),
        (PEER_MAC, MY_IP, PEER, 64, 1)
    );
    let m = icmp::parse(ip.payload).unwrap();
    assert_eq!((m.kind, m.id, m.seq, m.body), (0, 0x1234, 7, &data[..]));
}

#[test]
fn echo_replies_are_rate_limited_to_one_hundred_a_second() {
    let mut c = up();
    let mut sent = 0;
    for i in 0..150u16 {
        c.ingress(&echo_frame(PEER, MY_IP, false, 1, i, b"x"), 5);
        sent += drain(&mut c, 5).len();
    }
    assert_eq!(sent, 100);
    assert_eq!(c.counters().icmp_echo_rate_limited, 50);
    c.ingress(&echo_frame(PEER, MY_IP, false, 1, 999, b"x"), 5 + SEC);
    assert_eq!(drain(&mut c, 5 + SEC).len(), 1, "the bucket refilled");
}

#[test]
fn an_echo_to_a_broadcast_address_is_not_answered() {
    let mut c = up();
    c.ingress(&echo_frame(PEER, BROADCAST_IP, false, 1, 1, b"x"), 0);
    c.ingress(&echo_frame(PEER, [10, 0, 2, 255], false, 1, 2, b"x"), 0);
    assert!(drain(&mut c, 0).is_empty());
}

#[test]
fn an_echo_reply_goes_to_the_endpoint_with_that_identifier() {
    let mut c = up();
    let (a, ida) = c.open_echo(false).unwrap();
    let (b, idb) = c.open_echo(false).unwrap();
    assert_ne!(ida, idb, "identifiers are unique among live endpoints");
    let ev = c.ingress(&echo_frame(GW, MY_IP, true, idb, 3, b"pong"), 0);
    assert_eq!(
        ev,
        vec![Event::EchoReply {
            ep: b,
            src: GW,
            seq: 3,
            ttl: 64,
            payload: b"pong".to_vec()
        }]
    );
    assert!(c
        .ingress(&echo_frame(GW, MY_IP, true, 0xbeef, 1, b""), 0)
        .is_empty());
    assert_eq!(c.counters().icmp_unmatched, 1);
    c.close(a);
    c.close(b);
    let (_, id3) = c.open_echo(false).unwrap();
    assert!(
        id3 != ida && id3 != idb,
        "a freed identifier is not reused at once"
    );
}

#[test]
fn a_ping_goes_to_the_gateway_through_arp() {
    let mut c = up();
    let (ep, id) = c.open_echo(false).unwrap();
    c.send_echo(ep, GW, 1, b"hi", 0, 0).unwrap();
    let out = drain(&mut c, 0);
    let a = arp::parse(eth::parse(&out[0]).unwrap().payload).unwrap();
    assert_eq!(a.tpa, GW);
    let reply = arp::Arp {
        op: 2,
        sha: GW_MAC,
        spa: GW,
        tha: ME,
        tpa: MY_IP,
    };
    c.ingress(&arp_frame(ME, reply), 1);
    let out = drain(&mut c, 1);
    let (e, ip) = parse_ip(&out[0]);
    assert_eq!((e.dst, ip.header.dst), (GW_MAC, GW));
    let m = icmp::parse(ip.payload).unwrap();
    assert_eq!((m.kind, m.id, m.seq, m.body), (8, id, 1, &b"hi"[..]));
}

// ---- UDP ----

#[test]
fn udp_is_delivered_to_the_bound_endpoint() {
    let mut c = up();
    let (ep, port) = c.open_udp(7777, None, false).unwrap();
    assert_eq!(port, 7777);
    let ev = c.ingress(&udp_frame(PEER, MY_IP, 4000, 7777, b"abc"), 0);
    assert_eq!(
        ev,
        vec![Event::Deliver {
            ep,
            src: PEER,
            src_port: 4000,
            payload: b"abc".to_vec()
        }]
    );
    assert_eq!(c.open_udp(7777, None, false), Err(BindError::AddrInUse));
    c.close(ep);
    assert!(
        c.open_udp(7777, None, false).is_ok(),
        "the port is free at once"
    );
}

#[test]
fn a_datagram_to_a_closed_port_gets_a_port_unreachable_rate_limited_per_peer() {
    let mut c = up();
    // one peer: a burst of six, then one a second (Linux's `icmp_ratelimit` per peer)
    for i in 0..15u16 {
        c.ingress(&udp_frame(PEER, MY_IP, 4000 + i, 9, b"x"), 3);
    }
    let out = drain(&mut c, 3);
    assert_eq!(out.len(), 6, "a burst of six to one peer");
    let (e, ip) = parse_ip(&out[0]);
    assert_eq!((e.dst, ip.header.proto), (PEER_MAC, 1));
    let m = icmp::parse(ip.payload).unwrap();
    assert_eq!((m.kind, m.code), (3, 3));
    assert_eq!(
        (m.body[0], m.body.len()),
        (0x45, 28),
        "the offending IP header and 8 bytes are quoted"
    );
    assert_eq!(c.counters().icmp_unreachable_rate_limited, 9);
    // another peer has a burst of its own
    for i in 0..8u16 {
        c.ingress(&udp_frame(GW, MY_IP, 4000 + i, 9, b"x"), 3);
    }
    assert_eq!(drain(&mut c, 3).len(), 6);
    // a second later the first peer has one more
    for i in 0..3u16 {
        c.ingress(&udp_frame(PEER, MY_IP, 5000 + i, 9, b"x"), 3 + SEC);
    }
    assert_eq!(
        drain(&mut c, 3 + SEC).len(),
        1,
        "one a second after the burst"
    );
    // never for a broadcast destination
    let mut c = up();
    c.ingress(&udp_frame(PEER, BROADCAST_IP, 4000, 9, b"x"), 0);
    c.ingress(&udp_frame(PEER, [10, 0, 2, 255], 4000, 9, b"x"), 0);
    assert!(drain(&mut c, 0).is_empty());
}

#[test]
fn the_peer_table_of_the_rate_limit_is_bounded() {
    let mut c = up();
    // 3000 different peers each get a port unreachable; the table keeps at most its bound, and the newest peer is always served
    for i in 0..3000u32 {
        let src = [10, 1, (i >> 8) as u8, i as u8];
        c.ingress(&udp_frame(src, MY_IP, 4000, 9, b"x"), 0);
        if i % 200 == 0 {
            drain(&mut c, 0);
        }
    }
    assert!(c.udp_peer_limits() <= PEER_LIMITS_MAX);
}

// ---- connected UDP (SKT5) ----

#[test]
fn a_connected_endpoint_drops_other_senders_before_they_are_queued() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    c.connect_udp(ep, Some((PEER, 4000))).unwrap();
    for i in 0..10_000u32 {
        let src = [10, 0, (i >> 8) as u8 % 2 + 3, i as u8];
        let ev = c.ingress(&udp_frame(src, MY_IP, 4000, 7777, b"x"), 0);
        assert!(
            ev.is_empty(),
            "a stranger's datagram never becomes an event"
        );
    }
    // the right address and the wrong port
    assert!(c
        .ingress(&udp_frame(PEER, MY_IP, 4001, 7777, b"x"), 0)
        .is_empty());
    assert_eq!(c.counters().udp_filtered, 10_001);
    assert_eq!(c.counters().udp_delivered, 0);
    // the peer is delivered
    let ev = c.ingress(&udp_frame(PEER, MY_IP, 4000, 7777, b"ok"), 0);
    assert_eq!(ev.len(), 1);
    assert_eq!(c.counters().udp_delivered, 1);
    // a filtered datagram draws no port unreachable (the port has an endpoint)
    assert!(drain(&mut c, 0).is_empty());
}

#[test]
fn connecting_again_and_disconnecting_change_the_filter() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    c.connect_udp(ep, Some((PEER, 4000))).unwrap();
    assert!(c
        .ingress(&udp_frame(GW, MY_IP, 53, 7777, b"x"), 0)
        .is_empty());
    // reconnect to the other
    c.connect_udp(ep, Some((GW, 53))).unwrap();
    assert_eq!(c.ingress(&udp_frame(GW, MY_IP, 53, 7777, b"x"), 0).len(), 1);
    assert!(c
        .ingress(&udp_frame(PEER, MY_IP, 4000, 7777, b"x"), 0)
        .is_empty());
    assert_eq!(c.udp_record(ep).unwrap().peer, Some((GW, 53)));
    // disconnect: everyone is delivered again
    c.connect_udp(ep, None).unwrap();
    assert_eq!(c.udp_record(ep).unwrap().peer, None);
    assert_eq!(
        c.ingress(&udp_frame(PEER, MY_IP, 4000, 7777, b"x"), 0)
            .len(),
        1
    );
    assert_eq!(c.connect_udp(999, None), Err(SendError::NoSuchEndpoint));
    let (echo, _) = c.open_echo(false).unwrap();
    assert_eq!(
        c.connect_udp(echo, Some((PEER, 1))),
        Err(SendError::NoSuchEndpoint)
    );
}

#[test]
fn the_cost_of_finding_an_endpoint_does_not_grow_with_their_number() {
    // (the work itself is timed, as no counter of the code under test can tell a scan from a look: 2000 datagrams for the last of n endpoints, the best of
    // five runs, the stranger's and the peer's alike. A scan of 5000 costs some fifty times a look of the map)
    let cost = |n: u16| {
        let mut c = up();
        for i in 0..n {
            let (ep, _) = c.open_udp(20_000 + i, None, false).unwrap();
            if i == n - 1 {
                c.connect_udp(ep, Some((PEER, 4000))).unwrap();
            }
        }
        let stranger = udp_frame(GW, MY_IP, 1, 20_000 + n - 1, b"x");
        let peer = udp_frame(PEER, MY_IP, 4000, 20_000 + n - 1, b"x");
        (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                for _ in 0..1000 {
                    c.ingress(&stranger, 0);
                    c.ingress(&peer, 0);
                    c.poll(0);
                }
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    let (few, many) = (cost(2), cost(5000));
    assert!(
        many < few * 4 + std::time::Duration::from_millis(5),
        "{many:?} for 5000 endpoints against {few:?} for 2"
    );
}

/// The first 28 bytes of a UDP datagram we sent from `sport` to `dst:dport`, as an ICMP error quotes it.
fn quoted_udp(dst: [u8; 4], sport: u16, dport: u16) -> Vec<u8> {
    our_packet(17, dst, sport, dport)
}

#[test]
fn a_port_unreachable_for_a_connected_endpoint_is_its_error_taken_once() {
    let mut c = up();
    let (ep, port) = c.open_udp(0, None, false).unwrap();
    c.connect_udp(ep, Some((FAR, 53))).unwrap();
    let ev = c.ingress(&unreachable_frame(GW, 3, &quoted_udp(FAR, port, 53)), 0);
    assert_eq!(ev, vec![Event::UdpError { ep }]);
    assert!(c.udp_record(ep).unwrap().error);
    // a second one while the first is not taken: still one error, and the event again (an edge for a bound watcher)
    let ev = c.ingress(&unreachable_frame(GW, 3, &quoted_udp(FAR, port, 53)), 0);
    assert_eq!(ev, vec![Event::UdpError { ep }]);
    assert!(c.take_udp_error(ep));
    assert!(!c.take_udp_error(ep), "taken once");
    assert!(!c.udp_record(ep).unwrap().error);
    // not for another destination, another code, an unconnected endpoint, or a port with no endpoint
    assert!(c
        .ingress(&unreachable_frame(GW, 3, &quoted_udp(FAR, port, 54)), 0)
        .is_empty());
    assert!(c
        .ingress(&unreachable_frame(GW, 1, &quoted_udp(FAR, port, 53)), 0)
        .is_empty());
    assert!(c
        .ingress(&unreachable_frame(GW, 3, &quoted_udp(FAR, port + 1, 53)), 0)
        .is_empty());
    c.connect_udp(ep, None).unwrap();
    assert!(c
        .ingress(&unreachable_frame(GW, 3, &quoted_udp(FAR, port, 53)), 0)
        .is_empty());
    assert!(!c.take_udp_error(ep));
    // (every one was counted as the UDP layer's)
    assert_eq!(c.counters().icmp_error_udp, 6);
}

#[test]
fn a_datagram_to_a_closed_local_port_is_refused_at_once() {
    let mut c = up();
    let (ep, port) = c.open_udp(0, None, false).unwrap();
    c.connect_udp(ep, Some(([127, 0, 0, 1], 9))).unwrap();
    c.send_udp(ep, [127, 0, 0, 1], 9, b"x", 1, 0).unwrap();
    let ev = c.poll(0);
    assert!(ev.contains(&Event::UdpError { ep }), "{ev:?}, port {port}");
    assert!(c.take_udp_error(ep));
    // the same to our own address
    c.send_udp(ep, MY_IP, 9, b"x", 2, 0).unwrap();
    c.connect_udp(ep, Some((MY_IP, 9))).unwrap();
    c.send_udp(ep, MY_IP, 9, b"x", 3, 0).unwrap();
    assert!(c.poll(0).contains(&Event::UdpError { ep }));
    // and nothing went to the wire
    assert!(drain(&mut c, 0).is_empty());
}

#[test]
fn the_loopback_refusal_is_not_limited_and_the_frames_are_limited_in_all() {
    // a client retrying against a dead local server is refused every time
    let mut c = up();
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    c.connect_udp(ep, Some(([127, 0, 0, 1], 9))).unwrap();
    for i in 0..40u32 {
        c.send_udp(ep, [127, 0, 0, 1], 9, b"x", i, 0).unwrap();
        let ev = c.poll(0);
        assert!(ev.contains(&Event::UdpError { ep }), "refusal {i}");
        assert!(c.take_udp_error(ep));
    }
    assert_eq!(c.counters().icmp_unreachable_rate_limited, 0);
    // frames to the wire: many sources, each within its own burst, are limited in all (no reflector)
    let mut c = up();
    for i in 0..5000u32 {
        let src = [10, 1 + (i >> 8) as u8, i as u8, 7];
        c.ingress(&udp_frame(src, MY_IP, 4000, 9, b"x"), 0);
    }
    let mut frames = 0;
    while !drain(&mut c, 0).is_empty() {
        frames += 1;
        assert!(frames < 5000);
    }
    assert!(
        c.counters().icmp_unreachable_sent <= u64::from(UNREACHABLES_PER_SEC),
        "{} sent",
        c.counters().icmp_unreachable_sent
    );
    assert!(c.counters().icmp_unreachable_rate_limited >= 4000);
}

#[test]
fn a_wire_packet_from_the_loopback_is_dropped_as_a_martian() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    c.connect_udp(ep, Some(([127, 0, 0, 1], 4000))).unwrap();
    let ev = c.ingress(&udp_frame([127, 0, 0, 1], MY_IP, 4000, 7777, b"spoof"), 0);
    assert!(ev.is_empty());
    assert_eq!(c.counters().rx_martian, 1);
}

#[test]
fn a_send_to_the_loopback_keeps_the_address_the_socket_is_bound_to() {
    let mut c = up();
    let (a, _) = c.open_udp(0, Some(MY_IP), false).unwrap();
    let (b, bp) = c.open_udp(0, None, false).unwrap();
    c.send_udp(a, [127, 0, 0, 1], bp, b"x", 1, 0).unwrap();
    let ev = c.poll(0);
    assert!(
        matches!(&ev[..], [Event::Deliver { ep, src, .. }] if *ep == b && *src == MY_IP),
        "{ev:?}"
    );
}

#[test]
fn a_padded_frame_delivers_only_what_the_ip_length_says() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    let mut f = udp_frame(PEER, MY_IP, 4000, 7777, b"Z");
    assert_eq!(f.len(), 14 + 20 + 8 + 1);
    f.resize(60, 0); // Ethernet padding
    let ev = c.ingress(&f, 0);
    assert_eq!(
        ev,
        vec![Event::Deliver {
            ep,
            src: PEER,
            src_port: 4000,
            payload: b"Z".to_vec()
        }]
    );
}

#[test]
fn udp_sends_are_checked() {
    let mut c = up();
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    assert_eq!(
        c.send_udp(ep, PEER, 9, &vec![0; UDP_MAX + 1], 0, 0),
        Err(SendError::TooBig),
        "1473 bytes"
    );
    assert!(
        c.send_udp(ep, PEER, 9, &vec![0; UDP_MAX], 0, 0).is_ok(),
        "1472 bytes"
    );
    assert_eq!(
        c.send_udp(ep, BROADCAST_IP, 9, b"x", 0, 0),
        Err(SendError::Refused),
        "broadcast needs privilege"
    );
    assert_eq!(
        c.send_udp(ep, [10, 0, 2, 255], 9, b"x", 0, 0),
        Err(SendError::Refused),
        "and so does the subnet broadcast"
    );
    assert_eq!(
        c.send_udp(999, PEER, 9, b"x", 0, 0),
        Err(SendError::NoSuchEndpoint)
    );
    let (pep, _) = c.open_udp(68, None, true).unwrap();
    c.send_udp(pep, BROADCAST_IP, 67, b"x", 0, 0).unwrap();
    let out = drain(&mut c, 0);
    let last = out.last().unwrap();
    assert_eq!(
        eth::parse(last).unwrap().dst,
        BROADCAST_MAC,
        "a privileged broadcast goes to the broadcast MAC"
    );
}

#[test]
fn routing_uses_the_gateway_off_link_and_fails_without_one() {
    let mut c = up();
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    c.send_udp(ep, FAR, 53, b"q", 0, 0).unwrap();
    let a = arp::parse(eth::parse(&drain(&mut c, 0)[0]).unwrap().payload).unwrap();
    assert_eq!(a.tpa, GW, "an off-link destination resolves the gateway");
    let mut c = Core::new(ME);
    c.link(true);
    c.configure(
        Config {
            gateway: [0; 4],
            ..cfg()
        },
        0,
    );
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    assert_eq!(
        c.send_udp(ep, FAR, 53, b"q", 0, 0),
        Err(SendError::NoRoute),
        "no gateway and off-link"
    );
}

#[test]
fn with_no_address_only_dhcp_is_accepted_and_sends_need_one() {
    let mut c = Core::new(ME);
    c.link(true);
    let (ep, _) = c.open_udp(0, None, false).unwrap();
    assert_eq!(
        c.send_udp(ep, PEER, 9, b"x", 0, 0),
        Err(SendError::NotConfigured)
    );
    let (dhcp_ep, _) = c.open_udp(68, None, true).unwrap();
    // a DHCP reply to the client port, broadcast: delivered
    let mut u = vec![0u8; 8 + 4];
    let n = udp::write(&mut u, GW, BROADCAST_IP, 67, 68, b"offr").unwrap();
    u.truncate(n);
    let f = ip_frame(BROADCAST_MAC, GW_MAC, hdr(GW, BROADCAST_IP, 17), &u);
    let ev = c.ingress(&f, 0);
    assert_eq!(ev.len(), 1);
    assert!(matches!(&ev[0], Event::Deliver { ep, .. } if *ep == dhcp_ep));
    // anything else is not for us
    c.ingress(&udp_frame(PEER, MY_IP, 1, 7777, b"x"), 0);
    assert_eq!(c.counters().rx_ip_not_for_us, 1);
    // a privileged endpoint may broadcast from 0.0.0.0
    c.send_udp(dhcp_ep, BROADCAST_IP, 67, b"disc", 0, 0)
        .unwrap();
    let out = drain(&mut c, 0);
    let (_, ip) = parse_ip(out.last().unwrap());
    assert_eq!(ip.header.src, [0; 4]);
}

// ---- S8 follow-up item 4: transports are dispatched, and an ICMP error reaches the one it quotes ----

/// A destination-unreachable from `from` to us, quoting the first 28 bytes of a packet `quoted_src` -> `quoted_dst`.
fn unreachable_frame(from: [u8; 4], code: u8, quoted: &[u8]) -> Vec<u8> {
    let mut m = vec![0u8; 8 + 28];
    let n = icmp::write_unreachable(&mut m, code, quoted).unwrap();
    m.truncate(n);
    ip_frame(ME, GW_MAC, hdr(from, MY_IP, 1), &m)
}

/// The IP packet (header and 8 bytes of payload) that we sent: protocol `proto`, ports `sport` and `dport`.
fn our_packet(proto: u8, dst: [u8; 4], sport: u16, dport: u16) -> Vec<u8> {
    let mut p = vec![0u8; 20 + 8];
    ipv4::write_header(&mut p, &hdr(MY_IP, dst, proto), 8).unwrap();
    p[20..22].copy_from_slice(&sport.to_be_bytes());
    p[22..24].copy_from_slice(&dport.to_be_bytes());
    p
}

#[test]
fn a_tcp_segment_reaches_the_tcp_layer_which_counts_a_bad_one_and_sends_nothing() {
    let mut c = up();
    c.ingress(&ip_frame(ME, PEER_MAC, hdr(PEER, MY_IP, 6), &[0; 20]), 0);
    assert_eq!(
        (
            c.counters().tcp_bad_header,
            c.counters().rx_unknown_protocol
        ),
        (1, 0)
    );
    assert!(
        drain(&mut c, 0).is_empty(),
        "a malformed segment draws no reset"
    );
}

#[test]
fn an_icmp_error_goes_to_the_transport_it_quotes() {
    let mut c = up();
    c.ingress(&unreachable_frame(GW, 3, &our_packet(17, FAR, 5000, 53)), 0);
    c.ingress(&unreachable_frame(GW, 1, &our_packet(17, FAR, 5001, 53)), 0);
    c.ingress(&unreachable_frame(GW, 3, &our_packet(6, FAR, 40000, 80)), 0);
    c.ingress(&unreachable_frame(GW, 3, &our_packet(1, FAR, 0, 0)), 0);
    let k = c.counters();
    assert_eq!(k.icmp_unreachable_received, 4);
    assert_eq!(
        (
            k.icmp_error_udp,
            k.icmp_error_tcp,
            k.icmp_error_other_protocol
        ),
        (2, 1, 1)
    );
    assert_eq!(k.icmp_error_malformed, 0);
}

#[test]
fn an_icmp_error_quoting_something_we_did_not_send_is_not_passed_on() {
    let mut c = up();
    // quoting a packet from somebody else's address
    let mut theirs = our_packet(17, FAR, 5000, 53);
    theirs[12..16].copy_from_slice(&PEER);
    c.ingress(&unreachable_frame(GW, 3, &theirs), 0);
    // too short to hold the ports, and not IPv4 at all
    c.ingress(
        &unreachable_frame(GW, 3, &our_packet(17, FAR, 5000, 53)[..22]),
        0,
    );
    let mut v6 = our_packet(17, FAR, 5000, 53);
    v6[0] = 0x65;
    c.ingress(&unreachable_frame(GW, 3, &v6), 0);
    let k = c.counters();
    assert_eq!(k.icmp_error_malformed, 3);
    assert_eq!((k.icmp_error_udp, k.icmp_error_tcp), (0, 0));
}

// ---- drops, each with exactly its counter ----

fn only(c: &Core, f: impl Fn(&Counters) -> u64, what: &str) {
    let k = c.counters();
    assert_eq!(f(k), 1, "{what}");
    let total = k.rx_runt
        + k.rx_not_for_us
        + k.rx_unknown_ethertype
        + k.rx_ip_malformed
        + k.rx_ip_checksum
        + k.rx_fragment
        + k.rx_ttl
        + k.rx_ip_not_for_us
        + k.rx_unknown_protocol
        + k.rx_icmp_malformed
        + k.rx_udp_malformed;
    assert_eq!(total, 1, "{what}: exactly one drop counter moved");
}

#[test]
fn every_kind_of_bad_frame_is_dropped_with_exactly_its_counter() {
    let good = udp_frame(PEER, MY_IP, 4000, 9, b"x");
    let mk = || {
        let mut c = up();
        c.open_udp(9, None, false).unwrap();
        c
    };
    let mut c = mk();
    c.ingress(&good[..10], 0);
    only(&c, |k| k.rx_runt, "a runt");
    let mut c = mk();
    let mut wrong_mac = good.clone();
    wrong_mac[0] ^= 0x10;
    c.ingress(&wrong_mac, 0);
    only(&c, |k| k.rx_not_for_us, "another station's frame");
    let mut c = mk();
    let mut ty = good.clone();
    ty[12] = 0x86;
    ty[13] = 0xdd;
    c.ingress(&ty, 0);
    only(&c, |k| k.rx_unknown_ethertype, "an IPv6 frame");
    let mut c = mk();
    let mut bad = good.clone();
    bad[24] ^= 1;
    c.ingress(&bad, 0);
    only(&c, |k| k.rx_ip_checksum, "a bad header checksum");
    let mut c = mk();
    let frag = ip_frame(
        ME,
        PEER_MAC,
        ipv4::Header {
            flags_frag: 0x2000,
            ..hdr(PEER, MY_IP, 17)
        },
        &[0; 16],
    );
    c.ingress(&frag, 0);
    only(&c, |k| k.rx_fragment, "a first fragment");
    let mut c = mk();
    let frag2 = ip_frame(
        ME,
        PEER_MAC,
        ipv4::Header {
            flags_frag: 0x00b9,
            ..hdr(PEER, MY_IP, 17)
        },
        &[0; 16],
    );
    c.ingress(&frag2, 0);
    only(&c, |k| k.rx_fragment, "a later fragment");
    let mut c = mk();
    let ttl0 = ip_frame(
        ME,
        PEER_MAC,
        ipv4::Header {
            ttl: 0,
            ..hdr(PEER, MY_IP, 17)
        },
        &[0; 16],
    );
    c.ingress(&ttl0, 0);
    only(&c, |k| k.rx_ttl, "ttl 0");
    let mut c = mk();
    c.ingress(&udp_frame(PEER, [10, 0, 2, 99], 1, 9, b"x"), 0);
    only(&c, |k| k.rx_ip_not_for_us, "another host's address");
    let mut c = mk();
    c.ingress(&ip_frame(ME, PEER_MAC, hdr(PEER, MY_IP, 99), &[0; 8]), 0);
    only(&c, |k| k.rx_unknown_protocol, "an unknown protocol");
    let mut c = mk();
    let mut mal = good.clone();
    mal[14] = 0x65;
    c.ingress(&mal, 0);
    only(&c, |k| k.rx_ip_malformed, "IP version 6 in an IPv4 frame");
}

#[test]
fn the_fragments_of_a_big_datagram_are_dropped_and_counted() {
    // slirp fragments a 3000-byte datagram: a first fragment of 1514 bytes (more-fragments set) and a later one
    let mut c = up();
    let first = ip_frame(
        ME,
        PEER_MAC,
        ipv4::Header {
            flags_frag: 0x2000,
            ..hdr(PEER, MY_IP, 17)
        },
        &vec![0u8; 1480],
    );
    let rest = ip_frame(
        ME,
        PEER_MAC,
        ipv4::Header {
            flags_frag: 0x00b9,
            ..hdr(PEER, MY_IP, 17)
        },
        &vec![0u8; 1480],
    );
    assert_eq!(first.len(), 1514);
    c.ingress(&first, 0);
    c.ingress(&rest, 0);
    assert_eq!(c.counters().rx_fragment, 2);
    assert!(drain(&mut c, 0).is_empty(), "nothing is answered");
}

#[test]
fn link_down_drops_everything_and_tells_the_endpoints() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    c.send_udp(ep, PEER, 9, b"x", 0, 0).unwrap();
    let ev = c.link(false);
    assert_eq!(
        ev,
        vec![Event::Notice {
            ep,
            code: notice::LINK_DOWN,
            cookie: 0,
            detail: 0
        }]
    );
    assert!(drain(&mut c, 0).is_empty(), "queued frames are gone");
    assert!(c
        .ingress(&udp_frame(PEER, MY_IP, 1, 7777, b"x"), 0)
        .is_empty());
    assert_eq!(
        c.counters().rx_runt,
        1,
        "counted as received while the link is down"
    );
    let ev = c.link(true);
    assert_eq!(
        ev,
        vec![Event::Notice {
            ep,
            code: notice::LINK_UP,
            cookie: 0,
            detail: 0
        }]
    );
    assert!(c.link(true).is_empty(), "no change, no notice");
}

#[test]
fn a_full_device_keeps_the_frames_for_later() {
    let mut c = up();
    c.ingress(&echo_frame(PEER, MY_IP, false, 1, 1, b"x"), 0);
    let mut d = Dev {
        full: true,
        ..Dev::default()
    };
    let (n, _) = c.egress(&mut d, 0, 10);
    assert_eq!(n, 0);
    assert_eq!(c.tx_queue_len(), 1);
    d.full = false;
    assert_eq!(c.egress(&mut d, 0, 10).0, 1);
    assert_eq!(c.egress(&mut d, 0, 10).0, 0);
}

#[test]
fn ephemeral_ports_rotate_and_do_not_reuse_a_freed_port_at_once() {
    let mut c = up();
    let (a, pa) = c.open_udp(0, None, false).unwrap();
    c.close(a);
    let (_, pb) = c.open_udp(0, None, false).unwrap();
    assert_ne!(pa, pb);
}

#[test]
fn the_counters_have_stable_ids_and_names() {
    let c = up();
    let pairs = c.counters().pairs();
    assert!(pairs.iter().any(|p| p.1 == "rx_fragment"));
    for (i, p) in pairs.iter().enumerate() {
        assert_eq!(usize::from(p.0), i);
    }
}

#[test]
fn echo_identifiers_are_never_shared_by_live_endpoints() {
    let mut c = up();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..65_535 {
        let (_, id) = c.open_echo(false).unwrap();
        assert!(seen.insert(id), "identifier {id} handed out twice");
    }
    assert_eq!(
        c.open_echo(false),
        Err(BindError::NoPorts),
        "all 65535 are taken"
    );
}

// ---- SIO5: the endpoint maps against the scans they replace (T332) ----

/// The endpoints as a list scanned from end to end, which is what the core did.
#[derive(Default)]
struct Scan {
    udp: Vec<(EpId, u16, Option<[u8; 4]>)>,
    echo: Vec<(EpId, u16)>,
    next_port: u16,
}

#[test]
fn the_endpoint_maps_say_what_the_scans_said() {
    for seed in 0..50u64 {
        let mut rng = netsim::Rng::new(seed);
        let mut c = up();
        let mut s = Scan {
            next_port: 49152,
            ..Scan::default()
        };
        for step in 0..400u64 {
            let now = step * 100 * MS;
            match rng.below(6) {
                0 | 1 => {
                    let port = match rng.below(3) {
                        0 => 0,
                        1 => 49152 + rng.below(12) as u16,
                        _ => 2000 + rng.below(6) as u16,
                    };
                    let addr = [None, Some(MY_IP), Some(PEER)][rng.below(3) as usize];
                    let used = |p: u16| s.udp.iter().any(|e| e.1 == p);
                    let want = if port == 0 {
                        let mut p = s.next_port;
                        while used(p) {
                            p = if p == 65535 { 49152 } else { p + 1 };
                        }
                        s.next_port = if p == 65535 { 49152 } else { p + 1 };
                        Ok(p)
                    } else if used(port) {
                        Err(BindError::AddrInUse)
                    } else {
                        Ok(port)
                    };
                    let got = c.open_udp(port, addr, false);
                    assert_eq!(got.map(|x| x.1), want, "seed {seed} step {step}");
                    if let Ok((ep, p)) = got {
                        s.udp.push((ep, p, addr));
                    }
                }
                2 => {
                    let (ep, ident) = c.open_echo(false).unwrap();
                    assert!(s.echo.iter().all(|e| e.1 != ident), "a live identifier");
                    s.echo.push((ep, ident));
                }
                3 => {
                    let n = s.udp.len() + s.echo.len();
                    if n > 0 {
                        let i = rng.below(n as u64) as usize;
                        let ep = if i < s.udp.len() {
                            s.udp.remove(i).0
                        } else {
                            s.echo.remove(i - s.udp.len()).0
                        };
                        c.close(ep);
                        assert_eq!(
                            c.send_udp(ep, PEER, 1, b"x", 0, now),
                            Err(SendError::NoSuchEndpoint)
                        );
                    }
                }
                4 => {
                    let port = match rng.below(2) {
                        0 => 49152 + rng.below(12) as u16,
                        _ => 2000 + rng.below(6) as u16,
                    };
                    let want = s
                        .udp
                        .iter()
                        .find(|e| e.1 == port && e.2.is_none_or(|a| a == MY_IP))
                        .map(|e| e.0);
                    let got = c.ingress(&udp_frame(PEER, MY_IP, 9, port, b"d"), now);
                    let got = got.iter().find_map(|e| match e {
                        Event::Deliver { ep, .. } => Some(*ep),
                        _ => None,
                    });
                    assert_eq!(got, want, "seed {seed} step {step}: port {port}");
                }
                _ => {
                    let ident = s
                        .echo
                        .get(rng.below(s.echo.len() as u64 + 1) as usize)
                        .map_or(60000, |e| e.1);
                    let want = s.echo.iter().find(|e| e.1 == ident).map(|e| e.0);
                    let got = c.ingress(&echo_frame(PEER, MY_IP, true, ident, 1, b"e"), now);
                    let got = got.iter().find_map(|e| match e {
                        Event::EchoReply { ep, .. } => Some(*ep),
                        _ => None,
                    });
                    assert_eq!(got, want, "seed {seed} step {step}: identifier {ident}");
                }
            }
            drain(&mut c, now);
            assert_eq!(c.endpoint_count(), s.udp.len() + s.echo.len());
        }
    }
}

#[test]
fn a_datagram_to_the_loopback_is_from_the_loopback() {
    let mut c = up();
    let (rx, rx_port) = c.open_udp(0, None, false).unwrap();
    let (tx, tx_port) = c.open_udp(0, None, false).unwrap();
    c.send_udp(tx, [127, 0, 0, 1], rx_port, b"hi", 1, 0)
        .unwrap();
    assert_eq!(
        c.poll(0),
        vec![Event::Deliver {
            ep: rx,
            src: [127, 0, 0, 1],
            src_port: tx_port,
            payload: b"hi".to_vec()
        }]
    );
    // so an endpoint connected to 127.0.0.1:rx_port takes it, and one connected to our own address does not
    c.connect_udp(rx, Some(([127, 0, 0, 1], tx_port))).unwrap();
    c.send_udp(tx, [127, 0, 0, 1], rx_port, b"hi", 2, 0)
        .unwrap();
    assert_eq!(c.poll(0).len(), 1);
    // to our own address it is from our own address
    c.connect_udp(rx, Some((MY_IP, tx_port))).unwrap();
    c.send_udp(tx, MY_IP, rx_port, b"hi", 3, 0).unwrap();
    assert_eq!(c.poll(0).len(), 1);
}

/// SKT3: a datagram sent to 0.0.0.0 port 0 goes to the peer the endpoint is connected to now, whichever process connected it, so that a process whose own copy of the peer is
/// stale needs no question; with none connected it is refused.
#[test]
fn a_send_to_the_unspecified_address_goes_to_the_connected_peer() {
    let mut c = up();
    let (ep, _) = c.open_udp(7777, None, false).unwrap();
    assert_eq!(
        c.send_udp(ep, [0; 4], 0, b"x", 1, 0),
        Err(SendError::Refused),
        "nothing connected"
    );
    c.connect_udp(ep, Some((PEER, 4000))).unwrap();
    c.send_udp(ep, [0; 4], 0, b"one", 2, 0).unwrap();
    let out = drain(&mut c, 0);
    let req = arp::parse(eth::parse(&out[0]).unwrap().payload).unwrap();
    assert_eq!(
        req.tpa, PEER,
        "the datagram is for the peer: it asks who has it"
    );
    // connected again elsewhere: the next send follows
    c.connect_udp(ep, Some((GW, 53))).unwrap();
    c.send_udp(ep, [0; 4], 0, b"two", 3, 0).unwrap();
    let out = drain(&mut c, 0);
    let req = arp::parse(eth::parse(&out[0]).unwrap().payload).unwrap();
    assert_eq!(req.tpa, GW, "and not the peer it had");
    // disconnected: refused again
    c.connect_udp(ep, None).unwrap();
    assert_eq!(
        c.send_udp(ep, [0; 4], 0, b"x", 4, 0),
        Err(SendError::Refused)
    );
}
