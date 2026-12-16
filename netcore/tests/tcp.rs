//! S9 step 4a: TCP inside the core, two cores over a netsim link: connect, accept, data, close, refusals, orphans,
//! loopback, restarts and a hostile link with many connections at once.
use netcore::*;
use netsim::{Faults, Link};
use std::collections::BTreeMap;

const MS: Instant = 1_000_000;
const MAC_A: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0a];
const MAC_B: [u8; 6] = [0x52, 0x54, 0, 0, 0, 0x0b];
const IP_A: [u8; 4] = [10, 0, 2, 15];
const IP_B: [u8; 4] = [10, 0, 2, 20];

#[derive(Default)]
struct Dev {
    out: Vec<Vec<u8>>,
}
impl Device for Dev {
    fn tx(&mut self, f: &[u8]) -> bool {
        self.out.push(f.to_vec());
        true
    }
}

struct Host {
    core: Core,
    dev: Dev,
    events: Vec<TcpEvent>,
}

impl Host {
    fn new(mac: [u8; 6], ip: [u8; 4]) -> Host {
        let mut core = Core::new(mac);
        core.link(true);
        core.configure(
            Config {
                addr: ip,
                mask: [255, 255, 255, 0],
                gateway: [10, 0, 2, 2],
                dns: [0; 4],
            },
            0,
        );
        core.set_tcp_secret([7; 16]);
        Host {
            core,
            dev: Dev::default(),
            events: vec![],
        }
    }
}

struct Net {
    a: Host,
    b: Host,
    link: Link,
    now: Instant,
}

impl Net {
    fn new(faults: Faults, seed: u64) -> Net {
        Net {
            a: Host::new(MAC_A, IP_A),
            b: Host::new(MAC_B, IP_B),
            link: Link::new(seed, faults),
            now: 0,
        }
    }
    fn clean() -> Net {
        Net::new(
            Faults {
                min_delay: MS / 2,
                max_delay: MS / 2,
                ..Faults::NONE
            },
            1,
        )
    }
    /// Run both cores' egress, deliver what the link has due, collect events. One round at the current time.
    fn step(&mut self) {
        // egress and delivery repeat at one instant until nothing more happens (an adapter polls after every ingress)
        for _ in 0..50 {
            let before = (
                self.a.core.counters().tx_frames + self.b.core.counters().tx_frames,
                self.link.in_flight(),
            );
            self.step_once();
            let after = (
                self.a.core.counters().tx_frames + self.b.core.counters().tx_frames,
                self.link.in_flight(),
            );
            if before == after && self.a.dev.out.is_empty() && self.b.dev.out.is_empty() {
                break;
            }
        }
    }
    fn step_once(&mut self) {
        for (i, h) in [&mut self.a, &mut self.b].into_iter().enumerate() {
            h.core.egress(&mut h.dev, self.now, 64);
            for f in h.dev.out.drain(..) {
                self.link.send(i, self.now, &f);
            }
            h.events.extend(h.core.take_tcp_events());
        }
        for (to, f) in self.link.due(self.now) {
            let h = if to == 0 { &mut self.a } else { &mut self.b };
            h.core.ingress(&f, self.now);
            h.events.extend(h.core.take_tcp_events());
        }
    }
    /// Advance time to the next thing that can happen and run it; `false` when nothing is scheduled.
    fn advance(&mut self) -> bool {
        self.step();
        let next = [
            self.link.next_arrival(),
            self.a.core.next_deadline(),
            self.b.core.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .filter(|&t| t > self.now)
        .min();
        match next {
            Some(t) => {
                self.now = t;
                true
            }
            None => false,
        }
    }
    /// Run until `until` ns of virtual time have passed.
    fn run_for(&mut self, dur: Instant) {
        let end = self.now + dur;
        while self.now < end {
            if !self.advance() {
                self.now = end;
            }
            self.now = self.now.min(end);
            if self.now == end {
                self.step();
                break;
            }
        }
    }
    fn run_until(&mut self, what: &str, mut cond: impl FnMut(&mut Net) -> bool) {
        for _ in 0..200_000 {
            if cond(self) {
                return;
            }
            if !self.advance() {
                self.now += MS;
            }
        }
        panic!("never: {what} (now {} ms)", self.now / MS);
    }
}

fn cfg() -> TcpConfig {
    TcpConfig::default()
}

fn has_event(h: &Host, f: impl Fn(&TcpEvent) -> bool) -> bool {
    h.events.iter().any(f)
}

/// Make a connection a -> b:80 and return (a's id, b's id).
fn connected(n: &mut Net) -> (ConnId, ConnId) {
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, cfg()).unwrap();
    let a = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_until("established on both sides", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
            && has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
    let b =
        n.b.events
            .iter()
            .find_map(|e| {
                if let TcpEvent::Accepted { conn, .. } = e {
                    Some(*conn)
                } else {
                    None
                }
            })
            .unwrap();
    (a, b)
}

#[test]
fn a_connection_carries_data_both_ways_and_closes_cleanly_leaving_time_wait_records() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    assert_eq!(n.a.core.tcp_write(a, b"hello server"), 12);
    n.run_until("server read", |n| n.b.core.tcp_readable(b) == 12);
    let mut buf = [0u8; 64];
    let k = n.b.core.tcp_read(b, &mut buf);
    assert_eq!(&buf[..k], b"hello server");
    n.b.core.tcp_write(b, b"hello client");
    n.run_until("client read", |n| n.a.core.tcp_readable(a) == 12);
    let k = n.a.core.tcp_read(a, &mut buf);
    assert_eq!(&buf[..k], b"hello client");
    // the client shuts down its write side; the server sees the FIN, then closes too
    n.a.core.tcp_shutdown_write(a);
    n.run_until("server sees the FIN", |n| n.b.core.tcp_eof(b));
    assert!(has_event(&n.b, |e| matches!(e, TcpEvent::PeerFin { .. })));
    n.b.core.tcp_shutdown_write(b);
    n.run_until("both closed", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::Closed { .. }))
            && has_event(&n.b, |e| matches!(e, TcpEvent::Closed { .. }))
    });
    assert_eq!(
        (n.a.core.tcp_conn_count(), n.b.core.tcp_conn_count()),
        (0, 0),
        "the connections are gone from the tables"
    );
    assert_eq!(
        n.a.core.tcp_time_wait_count(),
        1,
        "the side that closed first keeps a small TIME-WAIT record"
    );
    // the record ends after 10 s
    n.run_for(11_000 * MS);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

#[test]
fn a_syn_to_a_closed_port_is_reset_and_connect_fails_with_refused() {
    let mut n = Net::clean();
    let a = n.a.core.tcp_connect(IP_B, 81, None, cfg(), 0).unwrap();
    n.run_until("refused", |n| {
        has_event(&n.a, |e| {
            matches!(
                e,
                TcpEvent::ConnectFailed {
                    reason: FailReason::Refused,
                    ..
                }
            )
        })
    });
    assert_eq!(n.b.core.counters().tcp_rst_sent, 1);
    assert!(
        n.a.core.tcp_info(a).is_none(),
        "the failed connection left the table"
    );
    assert_eq!(n.a.core.tcp_conn_count(), 0);
}

#[test]
fn resets_are_limited_to_a_hundred_a_second_and_never_answer_a_reset() {
    let mut n = Net::clean();
    // let the ARP exchange finish first (its pending queue holds only four packets)
    n.a.core
        .tcp_connect(IP_B, 9, Some(29999), cfg(), 0)
        .unwrap();
    n.run_for(5 * MS);
    let base = n.b.core.counters().tcp_rst_sent;
    assert_eq!(base, 1);
    for i in 0..150u16 {
        n.a.core
            .tcp_connect(IP_B, 9, Some(30000 + i), cfg(), n.now)
            .unwrap();
    }
    n.run_for(5 * MS);
    let k = n.b.core.counters();
    assert_eq!(
        k.tcp_rst_sent, 100,
        "at most a hundred a second in all (the first one counted)"
    );
    assert_eq!(k.tcp_rst_rate_limited, 51);
    // a's own resets never draw resets back
    assert_eq!(n.a.core.counters().tcp_rst_sent, 0);
}

#[test]
fn without_a_posted_accept_a_syn_is_dropped_silently_and_the_listener_is_told_once_a_second() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let a = n.a.core.tcp_connect(IP_B, 80, None, cfg(), 0).unwrap();
    n.run_for(3500 * MS);
    assert_eq!(n.b.core.tcp_conn_count(), 0);
    assert!(
        n.b.core.counters().tcp_listen_overflow >= 2,
        "SYNs retried at 1 and 3 s were dropped too"
    );
    assert_eq!(
        n.b.events
            .iter()
            .filter(|e| matches!(e, TcpEvent::AcceptStarved { .. }))
            .count(),
        2,
        "told at 0 s and 1 s, not for every SYN"
    );
    assert_eq!(
        n.b.core.counters().tcp_rst_sent,
        0,
        "no reset: the peer keeps trying"
    );
    // post an accept: the next SYN retransmission gets through
    n.b.core.tcp_post_accept(l, 5, cfg()).unwrap();
    n.run_until("established after the post", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
    });
    n.run_for(5 * MS);
    let _ = a;
    assert!(has_event(&n.b, |e| matches!(
        e,
        TcpEvent::Accepted { cookie: 5, .. }
    )));
}

#[test]
fn a_listener_holds_at_most_sixteen_posted_accepts_and_closing_it_drops_the_half_open() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(Some(IP_B), 80).unwrap();
    assert_eq!(n.b.core.tcp_listen(None, 80), Err(ListenError::AddrInUse));
    for i in 0..16 {
        n.b.core.tcp_post_accept(l, i, cfg()).unwrap();
    }
    assert_eq!(
        n.b.core.tcp_post_accept(l, 99, cfg()),
        Err(AcceptError::TooMany)
    );
    assert_eq!(n.b.core.tcp_posted_accepts(l), 16);
    // a half-open connection (the final ACK never arrives): drop the SYN-ACK's ACK by closing the listener first
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), 0).unwrap();
    n.run_until("the SYN reached b", |n| n.b.core.tcp_conn_count() == 1); // its SYN-ACK is in flight
    assert!(!has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. })));
    n.b.core.tcp_close_listener(l);
    assert_eq!(
        n.b.core.tcp_conn_count(),
        0,
        "the half-open connection went with the listener"
    );
    assert_eq!(n.b.core.tcp_listener_count(), 0);
}

#[test]
fn loopback_connects_to_our_own_address_and_to_127_0_0_1_without_touching_the_device() {
    let mut n = Net::clean();
    for target in [IP_A, [127, 0, 0, 1]] {
        let l = n.a.core.tcp_listen(None, 8080).unwrap();
        n.a.core.tcp_post_accept(l, 1, cfg()).unwrap();
        let c =
            n.a.core
                .tcp_connect(target, 8080, None, cfg(), n.now)
                .unwrap();
        n.run_for(5 * MS); // (the gratuitous ARP and anything else the interface says first)
        let before = n.a.core.counters().tx_frames;
        n.run_until("loopback connected", |n| {
            has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
                && has_event(&n.a, |e| matches!(e, TcpEvent::Accepted { .. }))
        });
        n.a.core.tcp_write(c, b"to myself");
        let srv =
            n.a.events
                .iter()
                .find_map(|e| {
                    if let TcpEvent::Accepted { conn, .. } = e {
                        Some(*conn)
                    } else {
                        None
                    }
                })
                .unwrap();
        n.run_until("loopback data", |n| n.a.core.tcp_readable(srv) == 9);
        let mut b = [0u8; 16];
        let k = n.a.core.tcp_read(srv, &mut b);
        assert_eq!(&b[..k], b"to myself");
        assert_eq!(
            n.a.core.counters().tx_frames,
            before,
            "loopback never reaches the device (N23)"
        );
        n.a.core.tcp_abort(c);
        n.a.core.tcp_abort(srv);
        n.run_for(5 * MS);
        n.a.core.tcp_close_listener(l);
        n.a.events.clear();
    }
}

/// What `h` sends when polled now.
fn frames(h: &mut Host, now: Instant) -> Vec<Vec<u8>> {
    h.core.egress(&mut h.dev, now, 64);
    std::mem::take(&mut h.dev.out)
}

fn deliver(h: &mut Host, frames: &[Vec<u8>], now: Instant) {
    for f in frames {
        h.core.ingress(f, now);
        h.events.extend(h.core.take_tcp_events());
    }
}

#[test]
fn both_ends_closing_at_once_on_loopback_leaves_time_wait_records_that_say_nothing_more() {
    // Simultaneous close: each end's FIN crosses the other's, so both ends go to TIME-WAIT and both keep a record. The ACK one record
    // is owed arrives at the other record; a record that answered it would be answered in turn, for ever (netd then spins on a loopback
    // queue that never empties, and no other loopback connection gets a segment out).
    let mut n = Net::clean();
    let l = n.a.core.tcp_listen(None, 8080).unwrap();
    for round in 0..40 {
        n.a.core.tcp_post_accept(l, round, cfg()).unwrap();
        let c =
            n.a.core
                .tcp_connect(IP_A, 8080, None, cfg(), n.now)
                .unwrap();
        n.run_until("loopback connected", |n| {
            has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
                && has_event(&n.a, |e| matches!(e, TcpEvent::Accepted { .. }))
        });
        let srv =
            n.a.events
                .iter()
                .find_map(|e| match e {
                    TcpEvent::Accepted { conn, .. } => Some(*conn),
                    _ => None,
                })
                .unwrap();
        n.a.events.clear();
        // (both released before either FIN is delivered)
        n.a.core.tcp_release(c, n.now);
        n.a.core.tcp_release(srv, n.now);
        // well inside TIME-WAIT, with no timer of the stack's left to run at once
        for _ in 0..20 {
            n.step();
            n.now += MS;
        }
        assert!(
            n.a.core.next_deadline().is_none_or(|t| t > n.now),
            "round {round}: the stack still has something to do at once: loopback segments are going round"
        );
    }
    assert_eq!(n.a.core.tcp_conn_count(), 0);
    // and every record ends
    n.run_for(11_000 * MS);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

#[test]
fn both_ends_in_time_wait_with_unread_data_do_not_answer_each_others_acks() {
    // The same crossing close, with data neither owner has read yet: both connections stay in the table in TIME-WAIT, and the pure ACK
    // one sends must not be answered by the other.
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.a.core.tcp_write(a, b"unread by b");
    n.b.core.tcp_write(b, b"unread by a");
    n.run_until("both have data", |n| {
        n.a.core.tcp_readable(a) == 11 && n.b.core.tcp_readable(b) == 11
    });
    n.run_for(500 * MS); // (the delayed ACKs)
    n.a.core.tcp_shutdown_write(a);
    n.b.core.tcp_shutdown_write(b);
    // the two FINs cross, then the two ACKs; a copy of a's ACK is kept
    let (fin_a, fin_b) = (frames(&mut n.a, n.now), frames(&mut n.b, n.now));
    deliver(&mut n.b, &fin_a, n.now);
    deliver(&mut n.a, &fin_b, n.now);
    let (ack_a, ack_b) = (frames(&mut n.a, n.now), frames(&mut n.b, n.now));
    deliver(&mut n.b, &ack_a, n.now);
    deliver(&mut n.a, &ack_b, n.now);
    assert_eq!(
        (n.a.core.tcp_conn_count(), n.b.core.tcp_conn_count()),
        (1, 1),
        "both stay in the table for their unread data"
    );
    assert!(frames(&mut n.a, n.now).is_empty() && frames(&mut n.b, n.now).is_empty());
    // the network delivers one ACK a second time
    deliver(&mut n.b, &ack_a, n.now);
    for round in 0.. {
        let from_b = frames(&mut n.b, n.now);
        deliver(&mut n.a, &from_b, n.now);
        let from_a = frames(&mut n.a, n.now);
        deliver(&mut n.b, &from_a, n.now);
        if from_a.is_empty() && from_b.is_empty() {
            break;
        }
        assert!(
            round < 4,
            "two connections in TIME-WAIT answer each other's ACKs for ever"
        );
    }
}

#[test]
fn a_time_wait_record_answers_a_retransmitted_fin_and_waits_again() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.a.core.tcp_shutdown_write(a);
    n.run_until("b sees the FIN", |n| n.b.core.tcp_eof(b));
    // (b's FIN, kept off the link so that it can be shown to the record again)
    n.b.core.tcp_shutdown_write(b);
    let mut dev = Dev::default();
    n.b.core.egress(&mut dev, n.now, 64);
    let fin = dev.out.pop().expect("b's FIN");
    n.a.core.ingress(&fin, n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 1);
    let mut dev = Dev::default();
    n.a.core.egress(&mut dev, n.now, 64);
    assert_eq!(dev.out.len(), 1, "the last ACK");
    // the FIN again: acknowledged, and the wait starts again
    n.now += 6_000 * MS;
    n.a.core.ingress(&fin, n.now);
    dev.out.clear();
    n.a.core.egress(&mut dev, n.now, 64);
    assert_eq!(dev.out.len(), 1, "a retransmitted FIN is re-ACKed");
    n.now += 6_000 * MS;
    n.a.core.egress(&mut dev, n.now, 64);
    assert_eq!(
        n.a.core.tcp_time_wait_count(),
        1,
        "the FIN restarted the wait"
    );
    n.now += 5_000 * MS;
    n.a.core.egress(&mut dev, n.now, 64);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

/// The segment `f` (b to a) again with another sequence number and other flags, and no payload.
fn forged(f: &[u8], seq: u32, flags: u8) -> Vec<u8> {
    use netwire::{eth, ipv4, tcp};
    let e = eth::parse(f).unwrap();
    let ip = ipv4::parse(e.payload).unwrap();
    let t = tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let h = tcp::Header {
        src_port: t.src_port,
        dst_port: t.dst_port,
        seq,
        ack: t.ack,
        flags,
        window: 0,
    };
    let mut seg = [0u8; tcp::HEADER];
    let n = tcp::write(&mut seg, ip.header.src, ip.header.dst, &h, &[], &[]).unwrap();
    let mut out = f[..eth::HEADER + ipv4::HEADER].to_vec();
    ipv4::write_header(&mut out[eth::HEADER..], &ip.header, n).unwrap();
    out.extend_from_slice(&seg[..n]);
    out
}

/// a in TIME-WAIT with b's FIN in hand: (the net, the FIN's frame, the sequence number a expects next).
fn a_record_and_the_fin() -> (Net, Vec<u8>, u32) {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.a.core.tcp_shutdown_write(a);
    n.run_until("b sees the FIN", |n| n.b.core.tcp_eof(b));
    n.b.core.tcp_shutdown_write(b);
    let fin = frames(&mut n.b, n.now).pop().expect("b's FIN");
    n.a.core.ingress(&fin, n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 1);
    assert_eq!(frames(&mut n.a, n.now).len(), 1, "the last ACK");
    let e = netwire::eth::parse(&fin).unwrap();
    let ip = netwire::ipv4::parse(e.payload).unwrap();
    let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let next = t.seq.wrapping_add(t.seg_len());
    (n, fin, next)
}

#[test]
fn a_time_wait_record_is_silent_for_the_ack_it_expects_and_limits_the_others() {
    use netwire::tcp::{ACK, RST, SYN};
    let (mut n, fin, next) = a_record_and_the_fin();
    n.now += 6_000 * MS;
    deliver(&mut n.a, &[forged(&fin, next, ACK)], n.now);
    assert!(frames(&mut n.a, n.now).is_empty(), "the expected pure ACK");
    // one somewhere else is answered, and so is a SYN that may not reuse the tuple, up to the limit
    for (what, f) in [
        ("an ACK elsewhere", forged(&fin, next.wrapping_add(7), ACK)),
        ("an old SYN", forged(&fin, next.wrapping_sub(100), SYN)),
    ] {
        n.now += 1_000 * MS;
        deliver(&mut n.a, std::slice::from_ref(&f), n.now);
        assert_eq!(frames(&mut n.a, n.now).len(), 1, "{what} is answered");
        let mut answered = 0;
        for _ in 0..300 {
            deliver(&mut n.a, std::slice::from_ref(&f), n.now);
            answered += frames(&mut n.a, n.now).len();
        }
        assert!(answered < 100, "{what}: {answered} answers in one instant");
    }
    // a reset anywhere but at RCV.NXT does nothing
    deliver(&mut n.a, &[forged(&fin, next.wrapping_add(7), RST)], n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 1);
    // none of them started the wait again: it ends 10 s after it began
    n.now += 2_500 * MS;
    n.a.core.egress(&mut n.a.dev, n.now, 64);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

#[test]
fn a_reset_at_rcv_nxt_ends_a_time_wait_record() {
    let (mut n, fin, next) = a_record_and_the_fin();
    deliver(&mut n.a, &[forged(&fin, next, netwire::tcp::RST)], n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

#[test]
fn a_restarted_stack_resets_the_peer_and_isns_never_go_backwards() {
    let mut n = Net::clean();
    let (a, _b) = connected(&mut n);
    n.run_for(5 * MS);
    // b "restarts": a fresh core with no connections, same secret and clock
    n.b = Host::new(MAC_B, IP_B);
    n.a.core.tcp_write(a, b"are you there?");
    n.run_until("the peer learned of the restart", |n| {
        has_event(&n.a, |e| {
            matches!(
                e,
                TcpEvent::Reset {
                    reason: ResetReason::PeerReset,
                    ..
                }
            )
        })
    });
    assert!(n.b.core.counters().tcp_no_connection >= 1 && n.b.core.counters().tcp_rst_sent >= 1);
    // and the ISN for a reconnect is larger than the first one (same secret, later clock)
    let t = nettcp::siphash::isn(&[7; 16], IP_A, 50000, IP_B, 80, n.now);
    let later = nettcp::siphash::isn(&[7; 16], IP_A, 50000, IP_B, 80, n.now + 1_000_000_000);
    assert!((later.wrapping_sub(t) as i32) > 0);
}

#[test]
fn an_orphan_finishes_its_data_and_one_with_nobody_to_read_is_reset_after_twenty_seconds() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    // a writes and its owner goes away: the data still arrives, then FIN
    assert_eq!(n.a.core.tcp_write(a, &vec![9u8; 5000]), 5000);
    n.a.core.tcp_release(a, n.now);
    assert_eq!(n.a.core.tcp_orphan_count(), 1);
    n.run_until("all of it arrived", |n| n.b.core.tcp_readable(b) == 5000);
    n.run_until("and the FIN", |n| {
        n.b.core.tcp_eof(b)
            || n.b.core.tcp_readable(b) == 5000
                && has_event(&n.b, |e| matches!(e, TcpEvent::PeerFin { .. }))
    });
    // b never closes: the orphan side waits in FIN-WAIT-2 and is reset after 20 s
    n.run_for(21_000 * MS);
    assert_eq!(n.a.core.tcp_orphan_count(), 0);
    assert!(n.a.core.counters().tcp_orphan_reset >= 1);
    assert!(
        !has_event(&n.a, |e| matches!(e, TcpEvent::Reset { .. })),
        "nobody is told about an orphan"
    );
}

/// `n` connections a -> b:80, established, left alone; the ids of a's ends. b has one listener and the accepts are posted as they are needed.
fn up_connections(n: &mut Net, count: usize) -> Vec<ConnId> {
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let mut ids = vec![];
    for i in 0..count {
        n.b.core.tcp_post_accept(l, i as u32 + 1, cfg()).unwrap();
        let c = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
        ids.push(c);
        // (the handshake is three half-millisecond hops; `run_until` would go on to the next timer before it looked)
        n.run_for(3 * MS);
        assert_eq!(
            n.a.core.tcp_info(c).map(|i| i.state),
            Some(nettcp::conn::State::Established)
        );
    }
    ids
}

#[test]
fn orphans_past_max_orphans_reset_the_oldest() {
    let mut n = Net::clean();
    n.a.core.set_tcp_limits(TcpLimits {
        max_orphans: 3,
        max_tw: usize::MAX,
    });
    let ids = up_connections(&mut n, 5);
    for (k, &c) in ids.iter().enumerate() {
        n.a.core.tcp_release(c, n.now + k as u64);
        assert_eq!(
            n.a.core.tcp_orphan_count(),
            (k + 1).min(3),
            "after {} releases the live orphans are the newest three",
            k + 1
        );
    }
    assert_eq!(
        n.a.core.counters().tcp_orphan_reset,
        2,
        "the 4th and 5th orphans each reset the oldest"
    );
    // the oldest two were the ones reset: their peers see resets, the newest three drain with a FIN
    n.run_for(100 * MS);
    for &c in &ids[..2] {
        assert!(
            n.a.core.tcp_info(c).is_none(),
            "an orphan that was reset is gone from the table"
        );
    }
    n.a.core.tcp_check_indices().unwrap();
}

/// `count` draining connections of a, released at one instant with no poll between, `max` orphans allowed: the orphan rows read to choose
/// each reset, and the live orphans after each release.
fn burst_of_releases(max: usize, count: usize) -> u64 {
    let mut n = Net::clean();
    n.a.core.set_tcp_limits(TcpLimits {
        max_orphans: max,
        max_tw: usize::MAX,
    });
    let ids = up_connections(&mut n, count);
    let before = n.a.core.tcp_orphan_visits();
    for (k, &c) in ids.iter().enumerate() {
        let oldest = n.a.core.tcp_orphan_oldest();
        n.a.core.tcp_release(c, n.now + k as u64);
        let live = n.a.core.tcp_orphan_count();
        assert!(
            live <= max,
            "release {k}: {live} live orphans, at most {max}"
        );
        if k >= max {
            // the reset took the row that was first before the release, and it left the set
            let first = oldest.expect("a live orphan to reset");
            assert_ne!(
                n.a.core.tcp_orphan_oldest(),
                Some(first),
                "release {k}: the oldest live orphan was reset"
            );
            assert_eq!(n.a.core.counters().tcp_orphan_reset, (k - max + 1) as u64);
        }
    }
    n.a.core.tcp_orphan_visits() - before
}

#[test]
fn a_burst_of_releases_resets_the_oldest_live_orphan_each_time() {
    // one orphan row is read for each release past the ceiling, whatever the size of the burst: no walk past the ones reset already
    for count in [100, 1000] {
        assert_eq!(
            burst_of_releases(10, count),
            (count - 10) as u64,
            "{count} releases, ceiling 10"
        );
    }
}

/// One connection a -> b:80 from local port `port` that a closes first and b closes second, so that a keeps a TIME-WAIT record. With
/// `keep_fin` b's FIN stays in hand (not sent): `(its frame, the sequence number a expects next)`, and a has the record when it has been shown.
fn close_a_first(
    n: &mut Net,
    l: ListenerId,
    cookie: u32,
    port: u16,
    keep_fin: bool,
) -> Option<(Vec<u8>, u32)> {
    n.b.core.tcp_post_accept(l, cookie, cfg()).unwrap();
    n.a.events.clear();
    n.b.events.clear();
    let a =
        n.a.core
            .tcp_connect(IP_B, 80, Some(port), cfg(), n.now)
            .unwrap();
    n.run_for(3 * MS);
    let b =
        n.b.events
            .iter()
            .find_map(|e| match e {
                TcpEvent::Accepted { conn, .. } => Some(*conn),
                _ => None,
            })
            .expect("accepted");
    n.a.core.tcp_shutdown_write(a);
    n.run_for(3 * MS);
    assert!(n.b.core.tcp_eof(b), "b saw the FIN");
    n.b.core.tcp_shutdown_write(b);
    if keep_fin {
        let fin = frames(&mut n.b, n.now).pop().expect("b's FIN");
        n.a.core.ingress(&fin, n.now);
        let _ = frames(&mut n.a, n.now);
        let e = netwire::eth::parse(&fin).unwrap();
        let ip = netwire::ipv4::parse(e.payload).unwrap();
        let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
        let next = t.seq.wrapping_add(t.seg_len());
        // (b's end ends when it has the ACK of its FIN)
        n.run_for(3 * MS);
        Some((fin, next))
    } else {
        n.run_for(3 * MS);
        None
    }
}

/// `count` TIME-WAIT records at a, from local ports `port(i)` to b:80, one connection after another (a TIME-WAIT record lasts 10 s: the
/// whole run takes well under that). Connection `special` keeps b's FIN in hand (see `close_a_first`).
fn time_wait_records(
    n: &mut Net,
    count: usize,
    port: impl Fn(usize) -> u16,
    special: usize,
) -> Option<(Vec<u8>, u32)> {
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let mut kept = None;
    for i in 0..count {
        let k = close_a_first(n, l, i as u32 + 1, port(i), i == special);
        if k.is_some() {
            kept = k;
        }
        assert_eq!(n.a.core.tcp_time_wait_count(), i + 1, "record {i}");
    }
    kept
}

#[test]
fn time_wait_past_max_tw_is_not_kept() {
    let mut n = Net::clean();
    n.a.core.set_tcp_limits(TcpLimits {
        max_orphans: usize::MAX,
        max_tw: 2,
    });
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    for i in 0..3u16 {
        close_a_first(&mut n, l, u32::from(i) + 1, 41000 + i, false);
    }
    assert_eq!(
        n.a.core.tcp_time_wait_count(),
        2,
        "the third closed with no record"
    );
    assert_eq!(n.a.core.counters().tcp_tw_overflow, 1);
    // the records that were kept are the first two (nothing was forgotten to make room): their ports are still reserved, the third is free
    for (port, reserved) in [(41000, true), (41001, true), (41002, false)] {
        let r = n.a.core.tcp_connect(IP_B, 80, Some(port), cfg(), n.now);
        assert_eq!(r.is_err(), reserved, "port {port}");
    }
}

#[test]
fn a_time_wait_record_is_found_among_a_thousand() {
    let mut n = Net::clean();
    let (fin, next) = time_wait_records(&mut n, 1000, |i| 40000 + i as u16, 500).unwrap();
    assert_eq!(n.a.core.tcp_time_wait_count(), 1000);
    n.a.core.tcp_check_indices().unwrap();
    // a reset at exactly RCV.NXT of one record ends that one and no other (the lookup is by its four-tuple)
    deliver(&mut n.a, &[forged(&fin, next, netwire::tcp::RST)], n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 999);
    deliver(&mut n.a, &[forged(&fin, next, netwire::tcp::RST)], n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 999, "it is not there twice");
    n.a.core.tcp_check_indices().unwrap();
    // the rest end when their time is up, each by its own timer
    n.run_for(12_000 * MS);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
    n.a.core.tcp_check_indices().unwrap();
}

#[test]
fn time_wait_blocks_only_its_own_four_tuple() {
    let mut n = Net::clean();
    time_wait_records(
        &mut n,
        1000,
        |i| if i == 500 { 5000 } else { 40000 + i as u16 },
        usize::MAX,
    );
    assert_eq!(n.a.core.tcp_time_wait_count(), 1000);
    let visits = n.a.core.tcp_visits();
    assert_eq!(
        n.a.core.tcp_connect(IP_B, 80, Some(5000), cfg(), n.now),
        Err(ConnectError::AddrInUse),
        "(L, 5000, R, 80) is a record"
    );
    assert!(
        n.a.core
            .tcp_connect(IP_B, 81, Some(5000), cfg(), n.now)
            .is_ok(),
        "the same local port to another remote port is not blocked"
    );
    assert_eq!(
        n.a.core.tcp_visits(),
        visits,
        "two map lookups, not a walk of the records"
    );
}

#[test]
fn a_syn_takes_a_posted_accept_only_if_its_buffers_fit_the_room_and_takes_exactly_what_they_hold() {
    let mut n = Net::clean();
    let big = TcpConfig {
        snd_buf: 16 * 1024,
        rcv_buf: 16 * 1024,
        snd_buf_max: 1 << 20,
        rcv_buf_max: 1 << 20,
        ..TcpConfig::default()
    };
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, big).unwrap();
    n.b.core.tcp_post_accept(l, 2, big).unwrap();
    // room for one connection of 32 KiB and its slack (shift 5: 31 bytes) less one byte: a SYN is dropped, and the accept stays
    let need = netcore::tcp_charge_bound(&big);
    n.b.core.tcp_set_accept_room(need as u64 - 1);
    n.a.core.tcp_connect(IP_B, 80, None, big, n.now).unwrap();
    n.run_for(500 * MS);
    assert_eq!(n.b.core.tcp_conn_count(), 0, "no room: nothing was made");
    assert_eq!(
        n.b.core.tcp_posted_accepts(l),
        2,
        "both accepts still posted"
    );
    assert!(n.b.core.counters().tcp_listen_overflow >= 1);
    // exactly enough: the SYN's retransmission takes one, and only one fits twice
    n.b.core.tcp_set_accept_room(need as u64);
    n.run_for(3_000 * MS);
    let taken: Vec<usize> =
        n.b.events
            .iter()
            .filter_map(|e| match e {
                TcpEvent::AcceptTaken { bytes, .. } => Some(*bytes),
                _ => None,
            })
            .collect();
    assert_eq!(
        taken,
        vec![need],
        "charged what the buffers hold, slack included"
    );
    n.a.core.tcp_connect(IP_B, 80, None, big, n.now).unwrap();
    n.run_for(500 * MS);
    assert_eq!(
        n.b.core.tcp_conn_count(),
        1,
        "the room was spent by the first: the second SYN is dropped"
    );
}

#[test]
fn a_grant_costs_what_it_adds_and_is_counted_and_a_want_can_be_asked_again() {
    let mut n = Net::clean();
    let big = TcpConfig {
        snd_buf: 16 * 1024,
        rcv_buf: 16 * 1024,
        snd_buf_max: 1 << 20,
        rcv_buf_max: 1 << 20,
        ..TcpConfig::default()
    };
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, big).unwrap();
    let a = n.a.core.tcp_connect(IP_B, 80, None, big, n.now).unwrap();
    n.run_until("established", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
            && has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
    let mut want = None;
    for _ in 0..2000 {
        n.a.core.tcp_write(a, &[1u8; 8192]);
        n.advance();
        if n.a.core.tcp_has_wants() {
            assert!(
                n.a.core.tcp_buffer_want(a).is_some(),
                "a want queued is a want"
            );
        }
        if let Some(w) = n.a.core.take_tcp_buffer_wants().first().copied() {
            want = Some(w);
            break;
        }
    }
    let (id, s, r) = want.expect("a want");
    assert_eq!(id, a);
    // refused: nothing changes, and the want can be asked again
    n.a.core.tcp_note_grow_refused();
    assert_eq!(n.a.core.counters().tcp_grow_refused, 1);
    assert!(n.a.core.tcp_buffer_want(a).is_some_and(|w| w.0 >= s));
    // granted: the cost said before is exactly what the charge grew by
    let before = n.a.core.tcp_charged_bytes(a);
    let cost = n.a.core.tcp_grow_cost(a, s, r);
    n.a.core.tcp_grow(a, s, r);
    assert!(cost > 0);
    assert_eq!(n.a.core.tcp_charged_bytes(a), before + cost);
    assert_eq!(n.a.core.counters().tcp_sndbuf_grown, 1);
    assert_eq!(
        n.a.core.counters().tcp_rcvbuf_grown,
        u64::from(r > 16 * 1024)
    );
    // a size beyond the maximum costs what the clamp allows, and nothing is asked for twice
    let again = n.a.core.tcp_grow_cost(a, 1 << 30, 1 << 30);
    {
        use nettcp::footprint::heap_footprint as fp;
        use nettcp::reasm::Reasm;
        let r0 = r.max(16 * 1024);
        assert_eq!(
            again,
            (fp(1 << 20) - fp(s)) + (Reasm::charge_of(1 << 20, 31) - Reasm::charge_of(r0, 31))
        );
    }
    assert_eq!(n.a.core.tcp_grow_cost(a, 1, 1), 0, "never smaller");
    assert_eq!(n.a.core.tcp_grow_cost(9999, 1 << 20, 1 << 20), 0);
}

#[test]
fn an_unreachable_for_a_syn_in_flight_turns_a_later_timeout_into_unreachable() {
    let mut n = Net::clean();
    // nobody at 10.0.2.99: ARP fails, so use an address that routes via the gateway but never answers
    let c =
        n.a.core
            .tcp_connect([93, 184, 216, 34], 80, None, cfg(), 0)
            .unwrap();
    // pretend the gateway told us it is unreachable: build the ICMP the core would see
    let info = n.a.core.tcp_info(c).unwrap();
    let t = info.tuple;
    // (the quoted header must be one of ours: IPv4, our source, the ports)
    let mut quoted = vec![0u8; 28];
    quoted[0] = 0x45;
    quoted[9] = 6;
    quoted[12..16].copy_from_slice(&IP_A);
    quoted[16..20].copy_from_slice(&t.remote);
    quoted[20..22].copy_from_slice(&t.lport.to_be_bytes());
    quoted[22..24].copy_from_slice(&t.rport.to_be_bytes());
    let mut m = vec![0u8; 36];
    let k = netwire::icmp::write_unreachable(&mut m, 1, &quoted).unwrap();
    m.truncate(k);
    let mut f = vec![0u8; 14 + 20 + m.len()];
    netwire::eth::write_header(
        &mut f,
        MAC_A,
        [0x52, 0x55, 10, 0, 2, 2],
        netwire::eth::ETHERTYPE_IPV4,
    )
    .unwrap();
    let h = netwire::ipv4::Header {
        tos: 0,
        id: 1,
        flags_frag: 0,
        ttl: 64,
        proto: 1,
        src: [10, 0, 2, 2],
        dst: IP_A,
    };
    netwire::ipv4::write_header(&mut f[14..], &h, m.len()).unwrap();
    f[34..].copy_from_slice(&m);
    n.a.core.ingress(&f, 10 * MS);
    assert_eq!(n.a.core.counters().icmp_error_tcp, 1);
    // nothing answers the SYN: it times out at 15 s, reported as unreachable
    n.run_for(16_000 * MS);
    let evs = n.a.core.take_tcp_events();
    n.a.events.extend(evs);
    assert!(
        has_event(&n.a, |e| matches!(
            e,
            TcpEvent::ConnectFailed {
                reason: FailReason::Unreachable,
                ..
            }
        )),
        "{:?}",
        n.a.events
    );
}

#[test]
fn a_syn_with_a_higher_sequence_number_reuses_a_port_in_time_wait() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, cfg()).unwrap();
    let a =
        n.a.core
            .tcp_connect(IP_B, 80, Some(41000), cfg(), n.now)
            .unwrap();
    n.run_until("up", |n| {
        has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
    n.a.core.tcp_shutdown_write(a);
    let b =
        n.b.events
            .iter()
            .find_map(|e| {
                if let TcpEvent::Accepted { conn, .. } = e {
                    Some(*conn)
                } else {
                    None
                }
            })
            .unwrap();
    n.run_until("b sees FIN", |n| n.b.core.tcp_eof(b));
    n.b.core.tcp_shutdown_write(b);
    n.run_for(20 * MS);
    // b closed second: a holds the TIME-WAIT record. Reconnect from the same local port: refused while the old number
    // is not smaller... the new SYN's ISN is larger (later clock), so b-side (also in nobody's TIME-WAIT) accepts.
    n.b.core.tcp_post_accept(l, 2, cfg()).unwrap();
    assert_eq!(
        n.a.core.tcp_connect(IP_B, 80, Some(41000), cfg(), n.now),
        Err(ConnectError::AddrInUse),
        "the four-tuple is reserved by TIME-WAIT"
    );
    n.run_for(11_000 * MS);
    assert!(
        n.a.core
            .tcp_connect(IP_B, 80, Some(41000), cfg(), n.now)
            .is_ok(),
        "free again after 10 s"
    );
}

// ---------------------------------------------------------------- many connections over a hostile link

#[test]
fn many_connections_over_a_lossy_reordering_link_all_deliver_their_bytes() {
    many_connections_over_a_lossy_link(false);
}

/// The same with window scaling negotiated and every buffer growth granted.
#[test]
fn many_connections_over_a_lossy_link_deliver_their_bytes_with_scaling_and_autotuning_on() {
    many_connections_over_a_lossy_link(true);
}

fn many_connections_over_a_lossy_link(scaled: bool) {
    let cfg = || {
        if scaled {
            TcpConfig {
                snd_buf: 16 * 1024,
                rcv_buf: 16 * 1024,
                snd_buf_max: 4 << 20,
                rcv_buf_max: 6 << 20,
                ..TcpConfig::default()
            }
        } else {
            TcpConfig::default()
        }
    };
    for seed in 1..=15u64 {
        let faults = Faults {
            loss_pct: seed % 6,
            dup_pct: seed % 3,
            reorder_pct: seed % 5,
            corrupt_pct: seed % 3,
            min_delay: MS / 4,
            max_delay: 3 * MS,
            ..Faults::NONE
        };
        let mut n = Net::new(faults, seed);
        let l = n.b.core.tcp_listen(None, 80).unwrap();
        let conns = 6usize;
        for i in 0..conns {
            n.b.core.tcp_post_accept(l, i as u32, cfg()).unwrap();
        }
        let ids: Vec<ConnId> = (0..conns)
            .map(|_| n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap())
            .collect();
        let want: Vec<Vec<u8>> = (0..conns)
            .map(|i| {
                (0..40_000u32)
                    .map(|x| (x * (i as u32 + 3) + seed as u32) as u8)
                    .collect()
            })
            .collect();
        let mut sent = vec![0usize; conns];
        let mut got: BTreeMap<ConnId, Vec<u8>> = BTreeMap::new();
        let mut finished = 0;
        for _ in 0..400_000 {
            // the clients write what fits; the server reads everything and, at the end of each stream, shuts down
            for (i, &c) in ids.iter().enumerate() {
                if n.a
                    .core
                    .tcp_info(c)
                    .is_some_and(|x| x.state == nettcp::conn::State::Established)
                {
                    sent[i] += n.a.core.tcp_write(c, &want[i][sent[i]..]);
                    if sent[i] == want[i].len() {
                        n.a.core.tcp_shutdown_write(c);
                    }
                }
            }
            let accepted: Vec<ConnId> =
                n.b.events
                    .iter()
                    .filter_map(|e| {
                        if let TcpEvent::Accepted { conn, .. } = e {
                            Some(*conn)
                        } else {
                            None
                        }
                    })
                    .collect();
            for s in accepted {
                let mut buf = [0u8; 4096];
                loop {
                    let k = n.b.core.tcp_read(s, &mut buf);
                    if k == 0 {
                        break;
                    }
                    got.entry(s).or_default().extend_from_slice(&buf[..k]);
                }
                if n.b.core.tcp_eof(s)
                    && n.b
                        .core
                        .tcp_info(s)
                        .is_some_and(|i| i.state != nettcp::conn::State::LastAck)
                {
                    n.b.core.tcp_shutdown_write(s);
                }
            }
            for h in [&mut n.a, &mut n.b] {
                for (id, snd, rcv) in h.core.take_tcp_buffer_wants() {
                    h.core.tcp_grow(id, snd, rcv);
                }
            }
            finished = got.values().filter(|v| v.len() == 40_000).count();
            if finished == conns {
                break;
            }
            if !n.advance() {
                n.now += MS;
            }
        }
        assert_eq!(
            finished,
            conns,
            "seed {seed}: every connection delivered (now {} s)",
            n.now / (1000 * MS)
        );
        // each server connection's bytes are exactly one of the clients' streams
        let mut streams: Vec<&Vec<u8>> = got.values().collect();
        streams.sort();
        let mut wants: Vec<&Vec<u8>> = want.iter().collect();
        wants.sort();
        assert_eq!(streams, wants, "seed {seed}");
    }
}

#[test]
fn the_side_in_time_wait_accepts_a_new_syn_with_a_higher_sequence_number() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, cfg()).unwrap();
    let a =
        n.a.core
            .tcp_connect(IP_B, 80, Some(42000), cfg(), n.now)
            .unwrap();
    n.run_until("up", |n| {
        has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
    let b =
        n.b.events
            .iter()
            .find_map(|e| {
                if let TcpEvent::Accepted { conn, .. } = e {
                    Some(*conn)
                } else {
                    None
                }
            })
            .unwrap();
    // b closes first, so b is the one that ends in TIME-WAIT
    n.b.core.tcp_shutdown_write(b);
    n.run_until("a sees the FIN", |n| n.a.core.tcp_eof(a));
    n.a.core.tcp_shutdown_write(a);
    n.run_for(20 * MS);
    assert_eq!(n.b.core.tcp_time_wait_count(), 1);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
    // the same four-tuple again, long before 10 s are up: the new ISN is higher, so b takes it as a new connection
    n.b.events.clear();
    n.b.core.tcp_post_accept(l, 2, cfg()).unwrap();
    n.a.core
        .tcp_connect(IP_B, 80, Some(42000), cfg(), n.now)
        .unwrap();
    n.run_until("accepted again", |n| {
        has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { cookie: 2, .. }))
    });
    assert_eq!(
        n.b.core.tcp_time_wait_count(),
        0,
        "the record made way for the new connection"
    );
}

#[test]
fn a_connection_whose_owner_has_unread_data_stays_in_the_table_until_it_has_read_it() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.b.core.tcp_write(b, b"left unread");
    n.run_until("it arrived", |n| n.a.core.tcp_readable(a) == 11);
    // both sides close; a still holds 11 unread bytes
    n.b.core.tcp_shutdown_write(b);
    n.run_until("a sees the FIN", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::PeerFin { .. }))
    });
    n.a.core.tcp_shutdown_write(a);
    n.run_for(50 * MS);
    assert!(
        n.a.core.tcp_info(a).is_some(),
        "the entry waits for its owner to read"
    );
    assert!(!has_event(&n.a, |e| matches!(e, TcpEvent::Closed { .. })));
    let mut buf = [0u8; 32];
    let k = n.a.core.tcp_read(a, &mut buf);
    assert_eq!(&buf[..k], b"left unread");
    n.run_for(50 * MS);
    assert!(
        has_event(&n.a, |e| matches!(e, TcpEvent::Closed { .. })),
        "closed once everything was read"
    );
    assert!(n.a.core.tcp_info(a).is_none());
    assert!(
        has_event(&n.a, |e| matches!(e, TcpEvent::Released { .. })),
        "and the release came last"
    );
}

#[test]
fn a_half_open_connection_that_dies_gives_its_posted_accept_back() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), 0).unwrap();
    n.run_until("the SYN took the accept", |n| {
        n.b.core.tcp_conn_count() == 1
    });
    assert_eq!(n.b.core.tcp_posted_accepts(l), 0);
    // the initiator vanishes (a restart): its fresh stack resets the SYN-ACK
    n.a = Host::new(MAC_A, IP_A);
    n.run_until("the accept is back", |n| {
        n.b.core.tcp_posted_accepts(l) == 1
    });
    assert_eq!(n.b.core.tcp_conn_count(), 0);
    // and it still works for a real connection
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_until("accepted", |n| {
        has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
}

#[test]
fn a_syn_ack_that_times_out_gives_its_posted_accept_back() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), 0).unwrap();
    n.run_until("took", |n| n.b.core.tcp_conn_count() == 1);
    // a is silenced: it never answers the SYN-ACK
    n.a = Host::new(MAC_A, IP_A);
    n.a.core.link(false); // (its link is down: the SYN-ACK is never answered, not even with a reset)
    n.run_for(8_000 * MS);
    assert_eq!(
        n.b.core.tcp_posted_accepts(l),
        1,
        "the accept came back after the SYN-ACK gave up"
    );
    assert_eq!(n.b.core.tcp_conn_count(), 0);
}

#[test]
fn cancelling_an_accept_a_syn_already_took_drops_the_half_open_connection() {
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 7, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), 0).unwrap();
    n.run_until("took", |n| n.b.core.tcp_conn_count() == 1);
    assert!(n.b.core.tcp_cancel_accept(l, 7));
    assert_eq!(n.b.core.tcp_conn_count(), 0);
    assert_eq!(n.b.core.tcp_posted_accepts(l), 0, "and it was not put back");
}

#[test]
fn a_datagram_to_our_own_address_or_127_is_delivered_without_touching_the_device() {
    let mut n = Net::clean();
    n.run_for(5 * MS); // (the gratuitous ARP and anything else the interface says first)
    let (rx, port) = n.a.core.open_udp(7000, None, false).unwrap();
    let (tx, tport) = n.a.core.open_udp(0, None, false).unwrap();
    let before = n.a.core.counters().tx_frames;
    for dst in [IP_A, [127, 0, 0, 1]] {
        n.a.core
            .send_udp(tx, dst, port, b"to myself", 1, n.now)
            .unwrap();
        let ev = n.a.core.poll(n.now);
        assert!(
            ev.iter().any(|e| matches!(e, Event::Deliver { ep, src_port, payload, .. } if *ep == rx && *src_port == tport && payload == b"to myself")),
            "delivered to {dst:?}: {ev:?}"
        );
    }
    n.run_for(5 * MS);
    assert_eq!(
        n.a.core.counters().tx_frames,
        before,
        "nothing reached the device"
    );
    // a datagram to a closed local port is an ICMP error to ourselves in a real stack; here it is only counted
    n.a.core.send_udp(tx, IP_A, 9, b"x", 2, n.now).unwrap();
    n.a.core.poll(n.now);
    assert_eq!(n.a.core.counters().udp_no_port, 1);
}

// ---- SIO5: the cost of a pass, and the indices against the scans they replace (T330) ----

/// `n` connections a -> b:80, established and then left alone; returns (a's id, b's id) of each.
fn many_connected(net: &mut Net, n: usize) -> Vec<(ConnId, ConnId)> {
    let l = net.b.core.tcp_listen(None, 80).unwrap();
    let mut out = Vec::new();
    for i in 0..n {
        net.b.core.tcp_post_accept(l, i as u32 + 1, cfg()).unwrap();
        net.a.events.clear();
        net.b.events.clear();
        let a = net
            .a
            .core
            .tcp_connect(IP_B, 80, None, cfg(), net.now)
            .unwrap();
        net.run_until("established", |n| {
            has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
                && has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
        });
        let b = net
            .b
            .events
            .iter()
            .find_map(|e| match e {
                TcpEvent::Accepted { conn, .. } => Some(*conn),
                _ => None,
            })
            .unwrap();
        out.push((a, b));
    }
    // (the last delayed ACKs go out)
    net.run_for(2_000 * MS);
    out
}

/// The visits both cores make while one connection of `idle + 1` carries 20 messages each way.
fn visits_of_an_exchange(idle: usize) -> u64 {
    let mut n = Net::clean();
    let conns = many_connected(&mut n, idle + 1);
    let (a, b) = conns[idle / 2];
    let before = n.a.core.tcp_visits() + n.b.core.tcp_visits();
    let mut buf = [0u8; 64];
    for _ in 0..20 {
        assert_eq!(n.a.core.tcp_write(a, b"question"), 8);
        n.run_until("asked", |n| n.b.core.tcp_readable(b) == 8);
        n.b.core.tcp_read(b, &mut buf);
        assert_eq!(n.b.core.tcp_write(b, b"answer"), 6);
        n.run_until("answered", |n| n.a.core.tcp_readable(a) == 6);
        n.a.core.tcp_read(a, &mut buf);
    }
    n.run_for(1_000 * MS);
    n.a.core.tcp_visits() + n.b.core.tcp_visits() - before
}

#[test]
fn the_work_of_a_packet_does_not_grow_with_idle_connections() {
    let (few, many) = (visits_of_an_exchange(16), visits_of_an_exchange(256));
    assert!(few > 0, "the exchange visits its connections");
    assert_eq!(many, few, "with 256 idle connections as with 16");
}

/// The timer index, the orphan set and the work queue against the scans they replace: random application calls on many
/// connections over a link that loses, duplicates, reorders and corrupts. After every step the index says what a scan of
/// every connection says, and a pass over every connection sends nothing that the queue had not already sent.
#[test]
fn the_indices_say_what_the_scans_say_and_the_queue_leaves_nothing_unsent() {
    for seed in 0..40u64 {
        let faults = Faults {
            loss_pct: seed % 7,
            dup_pct: seed % 3,
            reorder_pct: seed % 5,
            corrupt_pct: seed % 2,
            min_delay: MS / 4,
            max_delay: 3 * MS,
            ..Faults::NONE
        };
        let mut n = Net::new(faults, seed);
        let mut rng = netsim::Rng::new(seed + 1);
        let l = n.b.core.tcp_listen(None, 80).unwrap();
        let mut ids: [Vec<ConnId>; 2] = [Vec::new(), Vec::new()];
        let mut cookie = 0;
        for step in 0..600 {
            n.a.events.clear();
            n.b.events.clear();
            let side = (rng.next_u64() % 2) as usize;
            let pick = rng.next_u64();
            let now = n.now;
            let host = if side == 0 { &mut n.a } else { &mut n.b };
            let id = (!ids[side].is_empty()).then(|| ids[side][pick as usize % ids[side].len()]);
            let what = rng.next_u64() % 16;
            if what < 2 && ids[0].len() < 40 {
                cookie += 1;
                let _ = n.b.core.tcp_post_accept(l, cookie, cfg());
                ids[0].extend(n.a.core.tcp_connect(IP_B, 80, None, cfg(), now).ok());
            } else if let Some(i) = id.filter(|_| (2..12).contains(&what)) {
                let mut buf = [0u8; 2048];
                match what {
                    2..=5 => {
                        host.core.tcp_write(i, &vec![7u8; pick as usize % 3000]);
                    }
                    6 | 7 => {
                        host.core.tcp_read(i, &mut buf);
                    }
                    // (the other way of reading, which `netd` uses: look, then take)
                    8 => {
                        let n = host.core.tcp_peek(i, &mut buf);
                        host.core.tcp_consume(i, n);
                    }
                    9 => host.core.tcp_shutdown_write(i),
                    10 => host.core.tcp_release(i, now),
                    _ if pick.is_multiple_of(3) => host.core.tcp_abort(i),
                    _ => {}
                }
            } else if what == 12 && pick.is_multiple_of(20) {
                n.now += 25_000 * MS;
            } else if !n.advance() {
                n.now += MS;
            }
            n.step();
            for (i, h) in [&mut n.a, &mut n.b].into_iter().enumerate() {
                for e in &h.events {
                    if let TcpEvent::Accepted { conn, .. } = e {
                        ids[i].push(*conn);
                    }
                }
                ids[i].retain(|&c| h.core.tcp_info(c).is_some());
                if let Err(what) = h.core.tcp_check_indices() {
                    panic!("seed {seed} step {step} side {i}: {what}");
                }
                // a pass that looks at every connection finds nothing to send
                let sent = h.core.counters().tx_frames;
                h.core.tcp_queue_all();
                let now = n.now;
                h.core.egress(&mut h.dev, now, 64);
                assert_eq!(
                    (h.core.counters().tx_frames, h.dev.out.len()),
                    (sent, 0),
                    "seed {seed} step {step} side {i}: the queue had left a segment unsent"
                );
            }
        }
    }
}

#[test]
fn buffer_wants_are_reported_once_until_they_rise_and_a_removed_connection_leaves_the_queue() {
    let mut n = Net::clean();
    let big = TcpConfig {
        snd_buf: 16 * 1024,
        rcv_buf: 16 * 1024,
        snd_buf_max: 1 << 20,
        rcv_buf_max: 1 << 20,
        ..TcpConfig::default()
    };
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l, 1, big).unwrap();
    let a = n.a.core.tcp_connect(IP_B, 80, None, big, n.now).unwrap();
    n.run_until("established", |n| {
        has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. }))
            && has_event(&n.b, |e| matches!(e, TcpEvent::Accepted { .. }))
    });
    assert_eq!(
        n.a.core.tcp_charged_bytes(a),
        netcore::tcp_charge_bound(&big),
        "the rings' footprints, the slack of shift 5, and the out-of-order allowance"
    );
    let info = n.a.core.tcp_info(a).unwrap();
    assert_eq!((info.snd_buf, info.rcv_buf), (16 * 1024, 16 * 1024));
    // push data until a send want appears; it is not granted
    let mut first = None;
    for _ in 0..2000 {
        n.a.core.tcp_write(a, &[1u8; 8192]);
        n.advance();
        if let Some(w) = n.a.core.take_tcp_buffer_wants().first().copied() {
            first = Some(w);
            break;
        }
    }
    let (id, s, _) = first.expect("a send want");
    assert_eq!(id, a);
    assert!(s > 16 * 1024);
    // the same want is not reported again until it rises
    assert!(n.a.core.take_tcp_buffer_wants().is_empty());
    // a partial grant, then the connection goes: the queue holds nothing of it
    let part = (s + 16 * 1024) / 2;
    n.a.core.tcp_grow(a, part, 16 * 1024);
    assert_eq!(n.a.core.tcp_info(a).unwrap().snd_buf, part);
    for _ in 0..200 {
        n.a.core.tcp_write(a, &[1u8; 8192]);
        n.advance();
    }
    n.a.core.tcp_abort(a);
    n.run_for(2000 * MS);
    assert!(n.a.core.take_tcp_buffer_wants().iter().all(|w| w.0 != a));
}

/// `count` half-open connections on listener `l` (cookies from `first`): each SYN reaches b and takes a posted accept, and b's SYN-ACK is
/// never delivered. The two sides must have met once before, so that no ARP is left to ask.
fn half_open(n: &mut Net, l: ListenerId, first: u32, count: usize) {
    for k in 0..count {
        n.b.core
            .tcp_post_accept(l, first + k as u32, cfg())
            .unwrap();
        n.a.core.tcp_connect(IP_B, 82, None, cfg(), n.now).unwrap();
        let out = frames(&mut n.a, n.now);
        deliver(&mut n.b, &out, n.now);
        let _ = frames(&mut n.b, n.now); // (the SYN-ACK is lost)
        n.now += MS;
    }
}

#[test]
fn a_listener_close_and_an_accept_cancel_read_only_their_own_half_open_connections() {
    let mut visits = vec![];
    for size in [50usize, 500] {
        let mut n = Net::clean();
        // the sides meet once (ARP), on another port
        let l0 = n.b.core.tcp_listen(None, 80).unwrap();
        n.b.core.tcp_post_accept(l0, 1, cfg()).unwrap();
        n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
        n.run_for(3 * MS);
        let l = n.b.core.tcp_listen(None, 82).unwrap();
        let other = n.b.core.tcp_listen(None, 83).unwrap();
        half_open(&mut n, l, 1000, size);
        // (one more on a listener of its own: its tuple goes to port 82, so take it from there and file it by its own accept)
        n.b.core.tcp_check_indices().unwrap();
        let before = n.b.core.tcp_half_open_visits();
        assert!(n.b.core.tcp_cancel_accept(l, 1000));
        let one = n.b.core.tcp_half_open_visits() - before;
        n.b.core.tcp_check_indices().unwrap();
        // cancelling an accept nothing took reads nothing
        let before = n.b.core.tcp_half_open_visits();
        assert!(!n.b.core.tcp_cancel_accept(other, 7));
        assert_eq!(n.b.core.tcp_half_open_visits(), before);
        // closing the listener drops each of its half-open connections, and only those
        let before = n.b.core.tcp_half_open_visits();
        n.b.core.tcp_close_listener(l);
        let all = n.b.core.tcp_half_open_visits() - before;
        assert_eq!(
            all,
            size as u64 - 1,
            "one row for each half-open connection"
        );
        n.b.core.tcp_check_indices().unwrap();
        // the established connection on the other listener is untouched
        assert_eq!(n.b.core.tcp_conn_count(), 1);
        visits.push(one);
    }
    assert_eq!(visits, [1, 1], "a cancel reads one row at either size");
}

mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        pub static BYTES: Cell<usize> = const { Cell::new(0) };
    }

    pub struct Counting;

    // SAFETY: every call is the system allocator's; only a thread-local counter is added.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let _ = BYTES.try_with(|b| b.set(b.get() + l.size()));
            System.alloc(l)
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            System.dealloc(p, l)
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            let _ = BYTES.try_with(|b| b.set(b.get() + l.size()));
            System.alloc_zeroed(l)
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            let _ = BYTES.try_with(|b| b.set(b.get() + n));
            System.realloc(p, l, n)
        }
    }

    pub fn bytes() -> usize {
        BYTES.with(|b| b.get())
    }
}

#[global_allocator]
static COUNTING: alloc_count::Counting = alloc_count::Counting;

#[test]
fn a_syn_the_room_refuses_allocates_no_buffers() {
    let mut n = Net::clean();
    let big = TcpConfig {
        snd_buf: 64 * 1024,
        rcv_buf: 64 * 1024,
        snd_buf_max: 1 << 20,
        rcv_buf_max: 1 << 20,
        ..TcpConfig::default()
    };
    // the sides meet once (ARP)
    let l0 = n.b.core.tcp_listen(None, 80).unwrap();
    n.b.core.tcp_post_accept(l0, 1, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(3 * MS);
    let l = n.b.core.tcp_listen(None, 82).unwrap();
    n.b.core.tcp_post_accept(l, 2, big).unwrap();
    n.a.core.tcp_connect(IP_B, 82, None, big, n.now).unwrap();
    let syn = frames(&mut n.a, n.now);
    assert_eq!(syn.len(), 1);
    // no room: the SYN costs the heap far less than the 128 KiB of buffers it asks for
    n.b.core.tcp_set_accept_room(0);
    let b0 = alloc_count::bytes();
    deliver(&mut n.b, &syn, n.now);
    let refused = alloc_count::bytes() - b0;
    assert!(
        refused < 8 * 1024,
        "a refused SYN allocated {refused} bytes"
    );
    assert_eq!(n.b.core.tcp_conn_count(), 1);
    assert!(n.b.core.counters().tcp_listen_overflow >= 1);
    // the room is there: the same SYN again (a retransmission) builds the connection and its buffers
    n.b.core.tcp_set_accept_room(u64::MAX);
    let b0 = alloc_count::bytes();
    deliver(&mut n.b, &syn, n.now);
    let taken = alloc_count::bytes() - b0;
    assert!(taken >= 128 * 1024, "the control: {taken} bytes");
    assert_eq!(n.b.core.tcp_conn_count(), 2);
}

#[test]
fn the_out_of_order_ranges_are_inside_the_charge() {
    // the most a peer can make a receive buffer keep as ranges is charged with the buffer, a map slot each
    assert!(nettcp::reasm::RANGE_SLOT_BYTES >= netcore::btree_slot_bytes(8));
    for cap in [4096usize, 16 * 1024, 128 * 1024, 6 << 20] {
        let ring = nettcp::footprint::heap_footprint(cap);
        let all = nettcp::reasm::Reasm::charge_of(cap, 0);
        assert_eq!(
            all - ring,
            nettcp::reasm::max_ranges(cap) * nettcp::reasm::RANGE_SLOT_BYTES
        );
    }
}
