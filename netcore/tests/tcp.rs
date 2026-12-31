//! S9 step 4a: TCP inside the core, two cores over a netsim link: connect, accept, data, close, refusals, orphans,
//! loopback, restarts and a hostile link with many connections at once.
mod common;
use common::{CoreExt, Event};
use netcore::*;
use netsim::{Faults, Link};
use nettcp::conn::State;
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

/// The owner's admission, as a test sees it: a budget of bytes (`None`: no bound) that `admit` takes from and a `Released` event gives
/// back to, and a record of every ask.
#[derive(Default)]
struct Gate {
    budget: Option<usize>,
    asked: Vec<(ListenerId, usize, Admit)>,
    refunds: Vec<usize>,
}

impl EventSink for Gate {
    fn event(&mut self, _: netcore::Event<'_>) {}
}

impl Admission for Gate {
    fn admit(&mut self, l: ListenerId, bytes: usize, what: Admit) -> bool {
        self.asked.push((l, bytes, what));
        match &mut self.budget {
            Some(b) if *b < bytes => false,
            Some(b) => {
                *b -= bytes;
                true
            }
            None => true,
        }
    }
    fn refund(&mut self, _: ListenerId, bytes: usize) {
        self.refunds.push(bytes);
        if let Some(b) = &mut self.budget {
            *b += bytes;
        }
    }
}

struct Host {
    core: Core,
    dev: Dev,
    events: Vec<TcpEvent>,
    gate: Gate,
    /// The application's `accept` calls that are waiting for a connection, as `(a number to tell them by, the buffers asked for)` (the core keeps no
    /// such list: an application that calls `accept` with nothing waiting is answered so and looks again at the next arrival, which `absorb` does for it).
    posted: Vec<(ListenerId, u32, TcpConfig)>,
    /// What those calls took, in order: `(the number, the connection)`.
    taken: Vec<(u32, ConnId)>,
}

impl Host {
    /// An application that wants a connection of listener `l` (`cookie` names the call in the tests' checks).
    fn post(
        &mut self,
        l: ListenerId,
        cookie: u32,
        cfg: TcpConfig,
    ) -> Result<(), std::convert::Infallible> {
        self.posted.push((l, cookie, cfg));
        self.absorb();
        Ok(())
    }

    /// Take what the core reports: a connection that is released gives back what was admitted for it. Each waiting call takes the head of its listener's
    /// queue, if there is one.
    fn absorb(&mut self) {
        loop {
            for e in self.core.take_tcp_events() {
                if let (TcpEvent::Released { admitted, .. }, Some(b)) = (&e, &mut self.gate.budget)
                {
                    *b += *admitted;
                }
                self.events.push(e);
            }
            let Some(i) = self
                .posted
                .iter()
                .position(|(l, _, _)| self.core.tcp_queue_head(*l).is_some())
            else {
                break;
            };
            let (l, cookie, cfg) = self.posted.remove(i);
            let (conn, _, _) = self.core.tcp_accept(l, &cfg).unwrap();
            self.taken.push((cookie, conn));
        }
    }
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
            gate: Gate::default(),
            posted: vec![],
            taken: vec![],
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
            h.core.egress_with(&mut h.dev, self.now, 64, &mut h.gate);
            for f in h.dev.out.drain(..) {
                self.link.send(i, self.now, &f);
            }
            h.absorb();
            // (NLIM4: the running counts of frames held say what the queues hold, after every round of every test)
            h.core.check_frame_bytes().unwrap();
        }
        for (to, f) in self.link.due(self.now) {
            let h = if to == 0 { &mut self.a } else { &mut self.b };
            h.core.ingress_with(&f, self.now, &mut h.gate);
            h.absorb();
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
    n.b.post(l, 1, cfg()).unwrap();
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
fn loopback_connects_to_our_own_address_and_to_127_0_0_1_without_touching_the_device() {
    let mut n = Net::clean();
    for target in [IP_A, [127, 0, 0, 1]] {
        let l = n.a.core.tcp_listen(None, 8080).unwrap();
        n.a.post(l, 1, cfg()).unwrap();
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
        n.a.post(l, round, cfg()).unwrap();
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

/// FA11: a connection's untaken `Closed` does not swallow the abort that follows it. A connection in TIME-WAIT with unread data
/// whose timer fires while there is no room to send keeps its `Closed` waiting; the owner's release then aborts it, and that end
/// frees it (a `Closed` alone would keep the entry for bytes nobody will read).
#[test]
fn a_release_behind_an_untaken_closed_still_frees_the_connection() {
    for release in [false, true] {
        let mut n = Net::clean();
        let (a, b) = connected(&mut n);
        n.b.core.tcp_write(b, b"unread by a");
        n.run_until("a has data", |n| n.a.core.tcp_readable(a) == 11);
        n.run_for(500 * MS);
        n.a.core.tcp_shutdown_write(a);
        n.run_for(50 * MS);
        n.b.core.tcp_shutdown_write(b);
        n.run_for(50 * MS);
        assert_eq!(n.a.core.tcp_info(a).map(|i| i.state), Some(State::TimeWait));
        n.a.core.set_frame_budget(0);
        n.now += nettcp::conn::TIME_WAIT + SEC;
        frames(&mut n.a, n.now);
        if release {
            n.a.core.tcp_release(a, n.now);
        } else {
            n.a.core.tcp_abort(a);
        }
        n.a.core.set_frame_budget(usize::MAX);
        n.run_for(3_600 * SEC);
        assert_eq!(n.a.core.tcp_conn_count(), 0, "release={release}");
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
    forged_ack(f, seq, None, flags)
}

/// `f` rewritten as a bare segment with these numbers and flags (`ack`: `None` keeps the frame's).
fn forged_ack(f: &[u8], seq: u32, ack: Option<u32>, flags: u8) -> Vec<u8> {
    use netwire::{eth, ipv4, tcp};
    let e = eth::parse(f).unwrap();
    let ip = ipv4::parse(e.payload).unwrap();
    let t = tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let h = tcp::Header {
        src_port: t.src_port,
        dst_port: t.dst_port,
        seq,
        ack: ack.unwrap_or(t.ack),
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
        assert_eq!(
            answered, 9,
            "{what}: the record's 10 a second, one used above"
        );
    }
    // a reset anywhere but at RCV.NXT does nothing
    deliver(&mut n.a, &[forged(&fin, next.wrapping_add(7), RST)], n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 1);
    // none of them started the wait again: it ends 10 s after it began
    n.now += 2_500 * MS;
    n.a.core.egress(&mut n.a.dev, n.now, 64);
    assert_eq!(n.a.core.tcp_time_wait_count(), 0);
}

/// S9-SPEC (amendment 2026-12-29): the record goes on with its connection's reply limit; entering TIME-WAIT is no fresh allowance.
#[test]
fn a_time_wait_record_goes_on_with_its_connections_reply_limit() {
    use netwire::tcp::{ACK, SYN};
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.a.core.tcp_shutdown_write(a);
    n.run_until("b sees the FIN", |n| n.b.core.tcp_eof(b));
    n.run_for(2_000 * MS);
    n.b.core.tcp_shutdown_write(b);
    let fin = frames(&mut n.b, n.now).pop().expect("b's FIN");
    let e = netwire::eth::parse(&fin).unwrap();
    let ip = netwire::ipv4::parse(e.payload).unwrap();
    let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let mut answered = 0;
    for _ in 0..30 {
        deliver(&mut n.a, &[forged(&fin, t.seq, SYN)], n.now);
        answered += frames(&mut n.a, n.now).len();
    }
    assert_eq!(answered, 10, "the connection's replies, before TIME-WAIT");
    deliver(&mut n.a, std::slice::from_ref(&fin), n.now);
    assert_eq!(n.a.core.tcp_time_wait_count(), 1);
    assert_eq!(frames(&mut n.a, n.now).len(), 1, "the last ACK");
    let elsewhere = forged(&fin, t.seq.wrapping_add(t.seg_len() + 7), ACK);
    deliver(&mut n.a, &[elsewhere], n.now);
    assert!(frames(&mut n.a, n.now).is_empty(), "none left this second");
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

/// SKT3 (a defect SKT2's review found): a client that has written and closed has its FIN acknowledged before its owner's last handle goes (the stack shut the write side down at
/// the socket's end, the peer's ACK came, and only then was the connection released). The connection is in FIN-WAIT-2 then, with nothing unacknowledged: it is an orphan
/// that finishes, and not a connection to reset. The peer, which has not accepted it yet, still has the data and the FIN.
#[test]
fn a_release_after_the_fin_was_acknowledged_is_an_orphan_and_resets_nothing() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    assert_eq!(n.a.core.tcp_write(a, b"1234"), 4);
    n.a.core.tcp_shutdown_write(a);
    n.run_until("a's data and FIN were acknowledged", |n| {
        n.a.core.tcp_info(a).map(|i| i.state) == Some(nettcp::conn::State::FinWait2)
    });
    n.a.core.tcp_release(a, n.now);
    assert_eq!(
        n.a.core.tcp_orphan_count(),
        1,
        "a waits for b's FIN as an orphan"
    );
    n.run_for(100 * MS);
    assert!(
        !has_event(&n.b, |e| matches!(e, TcpEvent::Reset { .. })),
        "b was not reset"
    );
    assert_eq!(n.b.core.tcp_readable(b), 4, "the data is still there");
    assert!(n.b.core.tcp_info(b).is_some(), "and so is the connection");
    // b reads, closes, and the two end cleanly
    let mut buf = [0u8; 8];
    assert_eq!(n.b.core.tcp_read(b, &mut buf), 4);
    assert_eq!(&buf[..4], b"1234");
    n.b.core.tcp_shutdown_write(b);
    n.run_for(100 * MS);
    assert_eq!(n.a.core.tcp_orphan_count(), 0);
    assert_eq!(n.a.core.counters().tcp_orphan_reset, 0);
    n.a.core.tcp_check_indices().unwrap();
}

/// `n` connections a -> b:80, established, left alone; the ids of a's ends. b has one listener and the accepts are posted as they are needed.
fn up_connections(n: &mut Net, count: usize) -> Vec<ConnId> {
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let mut ids = vec![];
    for i in 0..count {
        n.b.post(l, i as u32 + 1, cfg()).unwrap();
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
    n.b.post(l, cookie, cfg()).unwrap();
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
    n.b.post(l, 1, big).unwrap();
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
    n.b.post(l, 1, cfg()).unwrap();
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
    n.b.post(l, 2, cfg()).unwrap();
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
            n.b.post(l, i as u32, cfg()).unwrap();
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
    n.b.post(l, 1, cfg()).unwrap();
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
    n.b.post(l, 2, cfg()).unwrap();
    n.a.core
        .tcp_connect(IP_B, 80, Some(42000), cfg(), n.now)
        .unwrap();
    n.run_until("accepted again", |n| n.b.taken.iter().any(|t| t.0 == 2));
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
        net.b.post(l, i as u32 + 1, cfg()).unwrap();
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

// ---- NLIM4: the work loop looks for room before it takes a connection ----

/// `conns` connections a -> b with 16 KiB written on each of a's, and no room for a frame: what a's passes visit while nothing can be sent,
/// and what the first pass after room comes back visits. `by_budget`: the room runs out in the frame byte budget, not the transmit queue.
fn visits_with_no_room(conns: usize, by_budget: bool) -> (u64, u64) {
    let mut n = Net::clean();
    let pairs = many_connected(&mut n, conns);
    // (the neighbour is still known: no ARP is needed for what follows)
    assert_eq!(n.a.core.arp_len(), 1);
    let now = n.now;
    let (ep, _) = n.a.core.open_udp(0, None, false).unwrap();
    if by_budget {
        let held = n.a.core.frames_held();
        n.a.core.set_frame_budget(held * FRAME_SLOT_BYTES); // (no free slot)
    } else {
        for i in 0..TX_QUEUE_MAX as u32 {
            n.a.core.send_udp(ep, IP_B, 9, &[0; 10], i, now).unwrap();
        }
        assert_eq!(n.a.core.tx_queue_len(), TX_QUEUE_MAX);
    }
    for &(a, _) in &pairs {
        assert_eq!(n.a.core.tcp_write(a, &[7; 16 * 1024]), 16 * 1024);
    }
    let v0 = n.a.core.tcp_visits();
    n.a.core.poll(now);
    n.a.core.poll(now);
    let blocked = n.a.core.tcp_visits() - v0;
    assert!(
        n.a.core.next_deadline().is_none_or(|d| d > 0),
        "with no room the core does not ask for a pass at once (it would spin)"
    );
    // room for a few frames
    if by_budget {
        let held = n.a.core.frames_held();
        n.a.core.set_frame_budget((held + 8) * FRAME_SLOT_BYTES);
    } else {
        let mut dev = Dev::default();
        n.a.core.egress_with(&mut dev, now, 8, &mut n.a.gate);
        assert_eq!(dev.out.len(), 8, "eight frames left the queue");
    }
    let v0 = n.a.core.tcp_visits();
    n.a.core.poll(now);
    let after = n.a.core.tcp_visits() - v0;
    n.a.core.check_frame_bytes().unwrap();
    (blocked, after)
}

#[test]
fn a_full_transmit_queue_costs_no_visits() {
    let mut seen = Vec::new();
    for (conns, by_budget) in [(100, false), (2000, false), (100, true), (2000, true)] {
        let (blocked, after) = visits_with_no_room(conns, by_budget);
        assert_eq!(
            blocked, 0,
            "{conns} connections, budget {by_budget}: a pass with no room visited some"
        );
        // (a new connection's initial window is three segments, RFC 5681: eight frames of room are filled by the first three of them)
        assert!(
            (1..=3).contains(&after),
            "{conns} connections, budget {by_budget}: the pass after room came back visited {after} (the ones that fill it, in order)"
        );
        seen.push(after);
    }
    assert_eq!(
        seen[0], seen[1],
        "2,000 queued connections cost what 100 do"
    );
    assert_eq!(seen[2], seen[3], "(and under the budget)");
}

#[test]
fn a_segment_for_a_forgotten_neighbour_waits_for_a_slot() {
    // the neighbour has been forgotten (sixty seconds without an answer): a segment is queued for ARP. With no free slot the connection
    // is not visited and nothing is sent into a drop.
    let mut n = Net::clean();
    let pairs = many_connected(&mut n, 1);
    let a = pairs[0].0;
    let now = n.now + 120_000 * MS;
    n.a.core.poll(now);
    assert_eq!(n.a.core.frames_held(), 0);
    n.a.core.set_frame_budget(0);
    assert_eq!(n.a.core.tcp_write(a, &[7; 4096]), 4096);
    let v0 = n.a.core.tcp_visits();
    n.a.core.poll(now);
    assert_eq!(n.a.core.tcp_visits() - v0, 0, "no slot: no visit");
    assert_eq!(
        n.a.core.counters().frame_budget_drops,
        0,
        "and nothing was sent into a drop"
    );
    n.a.core.set_frame_budget(8 * FRAME_SLOT_BYTES);
    n.a.core.poll(now);
    assert!(
        n.a.core.pending_len() > 0,
        "with room, the segments wait for ARP"
    );
    n.a.core.check_frame_bytes().unwrap();
}

/// D38: with the neighbour queues' share full, a connection whose neighbour is unresolved is not polled (nothing is sent into a drop) and does
/// not ask for another pass; it goes out when the share has room.
#[test]
fn a_segment_waits_while_the_neighbour_share_is_full() {
    let mut n = Net::clean();
    let pairs = many_connected(&mut n, 1);
    let a = pairs[0].0;
    let now = n.now + 120_000 * MS;
    n.a.core.poll(now);
    assert_eq!(n.a.core.frames_held(), 0);
    n.a.core.set_frame_budget(20 * FRAME_SLOT_BYTES); // a share of 10
    let (ep, _) = n.a.core.open_udp(0, None, false).unwrap();
    let mut silent = IP_B;
    silent[3] = 200;
    for i in 0..10 {
        n.a.core.send_udp(ep, silent, 9, b"x", i, now).unwrap();
    }
    assert_eq!(n.a.core.tcp_write(a, &[7; 4096]), 4096);
    let v0 = n.a.core.tcp_visits();
    n.a.core.poll(now);
    assert_eq!(n.a.core.tcp_visits() - v0, 0, "no share: no visit");
    assert_eq!(
        n.a.core.counters().frame_budget_drops,
        0,
        "and nothing was sent into a drop"
    );
    assert_ne!(
        n.a.core.next_deadline(),
        Some(0),
        "and no pass is asked for"
    );
    // the silent neighbour is given up after three requests: in that same pass the connection is asked for, and its segments wait for ARP
    for s in 1..=3 {
        n.a.core.poll(now + s * 1000 * MS);
    }
    assert!(n.a.core.pending_len() > 0);
    assert_eq!(n.a.core.counters().frame_budget_drops, 0);
    n.a.core.check_frame_bytes().unwrap();
}

/// D38: a connection that waits for the share is asked before anyone else can take the slots a given-up neighbour frees, so a sender that
/// refills the share before every pass cannot starve it (a connect that waits has no timer of its own).
#[test]
fn a_waiting_connection_gets_the_slots_a_given_up_neighbour_frees() {
    let mut n = Net::clean();
    let pairs = many_connected(&mut n, 1);
    let a = pairs[0].0;
    let now = n.now + 120_000 * MS;
    n.a.core.poll(now);
    n.a.core.set_frame_budget(20 * FRAME_SLOT_BYTES);
    let (ep, _) = n.a.core.open_udp(0, None, false).unwrap();
    assert_eq!(n.a.core.tcp_write(a, &[7; 4096]), 4096);
    let v0 = n.a.core.tcp_visits();
    for s in 0..8u64 {
        let mut silent = IP_B;
        silent[3] = 200 + s as u8;
        for i in 0..10 {
            let _ =
                n.a.core
                    .send_udp(ep, silent, 9, b"x", i, now + s * 1000 * MS);
        }
        n.a.core.poll(now + s * 1000 * MS);
    }
    assert!(n.a.core.tcp_visits() > v0, "it was never asked");
    n.a.core.check_frame_bytes().unwrap();
}

/// D38: a reset is not waited for (the connection goes at once, as it does when a segment is dropped for any other reason): with the share
/// full it is dropped and counted, never lost in silence.
#[test]
fn an_abort_while_the_neighbour_share_is_full_counts_its_reset() {
    let mut n = Net::clean();
    let pairs = many_connected(&mut n, 1);
    let a = pairs[0].0;
    let now = n.now + 120_000 * MS;
    n.a.core.poll(now);
    n.a.core.set_frame_budget(20 * FRAME_SLOT_BYTES);
    let (ep, _) = n.a.core.open_udp(0, None, false).unwrap();
    let mut silent = IP_B;
    silent[3] = 200;
    for i in 0..10 {
        n.a.core.send_udp(ep, silent, 9, b"x", i, now).unwrap();
    }
    n.a.core.tcp_abort(a);
    n.a.core.poll(now);
    assert_eq!(n.a.core.counters().frame_budget_drops, 1);
    n.a.core.check_frame_bytes().unwrap();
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
                let _ = n.b.post(l, cookie, cfg());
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
    n.b.post(l, 1, big).unwrap();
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

/// `count` half-open connections on b's port `port`: each SYN reaches b, and b's SYN-ACK is never delivered. The two sides must have met
/// once before, so that no ARP is left to ask.
fn half_open(n: &mut Net, port: u16, count: usize) {
    for _ in 0..count {
        n.a.core
            .tcp_connect(IP_B, port, None, cfg(), n.now)
            .unwrap();
        let out = frames(&mut n.a, n.now);
        deliver(&mut n.b, &out, n.now);
        let _ = frames(&mut n.b, n.now); // (the SYN-ACK is lost)
        n.now += MS;
    }
}

mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        pub static BYTES: Cell<usize> = const { Cell::new(0) };
        /// While non-zero, this thread's allocations of at least this many bytes fail (a null return), for the one call a test makes under it.
        pub static FAIL: Cell<usize> = const { Cell::new(0) };
    }

    fn failing(size: usize) -> bool {
        FAIL.try_with(|f| f.get() != 0 && size >= f.get())
            .unwrap_or(false)
    }

    pub struct Counting;

    // SAFETY: every call is the system allocator's; only a thread-local counter is added.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            if failing(l.size()) {
                return std::ptr::null_mut();
            }
            let _ = BYTES.try_with(|b| b.set(b.get() + l.size()));
            System.alloc(l)
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            System.dealloc(p, l)
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            if failing(l.size()) {
                return std::ptr::null_mut();
            }
            let _ = BYTES.try_with(|b| b.set(b.get() + l.size()));
            System.alloc_zeroed(l)
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            if failing(n) {
                return std::ptr::null_mut();
            }
            let _ = BYTES.try_with(|b| b.set(b.get() + n));
            System.realloc(p, l, n)
        }
    }
}

#[global_allocator]
static COUNTING: alloc_count::Counting = alloc_count::Counting;

#[test]
fn the_out_of_order_ranges_are_inside_the_charge() {
    // the most a peer can make a receive buffer keep as ranges is charged with the buffer: the room made for them
    for cap in [4096usize, 16 * 1024, 128 * 1024, 6 << 20] {
        let ring = nettcp::footprint::heap_footprint(cap);
        let all = nettcp::reasm::Reasm::charge_of(cap, 0);
        assert_eq!(
            all - ring,
            nettcp::reasm::ranges_footprint(nettcp::reasm::max_ranges(cap))
        );
    }
}

// ---------------------------------------------------------------------------------------------------- NLIM3: the accept queue

/// The sides have met once (ARP is answered), so that a SYN is not held back for a resolution.
fn met(n: &mut Net) {
    let l = n.b.core.tcp_listen(None, 79).unwrap();
    n.b.post(l, 1, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 79, None, cfg(), n.now).unwrap();
    n.run_for(3 * MS);
    n.b.core.tcp_close_listener(l);
    n.run_for(3 * MS);
    // (nothing of the meeting is left: its connection is reset on both sides and its records are gone)
    for c in 1..=2 {
        n.a.core.tcp_abort(c);
        n.b.core.tcp_abort(c);
    }
    n.run_for(30_000 * MS);
    assert_eq!(
        (n.a.core.tcp_conn_count(), n.b.core.tcp_conn_count()),
        (0, 0)
    );
    n.a.events.clear();
    n.b.events.clear();
    n.b.gate.asked.clear();
    n.a.gate.asked.clear();
}

/// The connections the application took, in order: `(the number of the call that took it, the connection, the peer's port)`.
fn accepted(h: &Host) -> Vec<(u32, ConnId, u16)> {
    h.events
        .iter()
        .filter_map(|e| match e {
            TcpEvent::Accepted { conn, remote, .. } => {
                let call = h.taken.iter().find(|t| t.1 == *conn).map_or(0, |t| t.0);
                Some((call, *conn, remote.1))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_listener_queues_its_backlog_of_connections_before_any_accept() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 3, cfg()).unwrap();
    let mut clients = vec![];
    for _ in 0..5 {
        let c = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
        clients.push(c);
        n.run_for(MS);
    }
    n.run_for(100 * MS);
    assert_eq!(n.b.core.tcp_queued(l), 3, "three handshakes completed");
    assert_eq!(n.b.core.tcp_half_open(l), 0);
    assert_eq!(n.b.core.tcp_conn_count(), 3);
    assert_eq!(
        n.b.core.counters().tcp_listen_overflow,
        2,
        "two SYNs were dropped"
    );
    assert!(accepted(&n.b).is_empty(), "nothing is accepted yet");
    assert_eq!(
        n.b.events
            .iter()
            .filter(|e| matches!(e, TcpEvent::Queued { listener } if *listener == l))
            .count(),
        3,
        "each connection that waits is said once, so that a client watching the listener hears of every arrival"
    );
    // the three that got through are connected on the client side; the others still try
    let up: Vec<ConnId> = clients
        .iter()
        .copied()
        .filter(|&c| {
            n.a.core
                .tcp_info(c)
                .is_some_and(|i| i.state == State::Established)
        })
        .collect();
    assert_eq!(up, clients[..3].to_vec());
    // data from a queued peer is acknowledged and held
    n.a.core.tcp_write(clients[1], b"queued bytes");
    n.run_for(100 * MS);
    assert_eq!(
        n.a.core.tcp_info(clients[1]).unwrap().unacked,
        0,
        "acknowledged by a connection nobody has accepted"
    );
    // three posts give three accepts in the order the SYNs came, with the data readable
    for k in 0..3 {
        n.b.post(l, 10 + k, cfg()).unwrap();
    }
    n.b.absorb();
    let got = accepted(&n.b);
    assert_eq!(got.len(), 3);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        [10, 11, 12],
        "each post took the oldest"
    );
    let ports: Vec<u16> = clients[..3]
        .iter()
        .map(|&c| n.a.core.tcp_info(c).unwrap().tuple.lport)
        .collect();
    assert_eq!(
        got.iter().map(|g| g.2).collect::<Vec<_>>(),
        ports,
        "in SYN order"
    );
    assert_eq!(n.b.core.tcp_readable(got[1].1), 12);
    assert_eq!(n.b.core.tcp_queued(l), 0);
    n.b.core.tcp_check_indices().unwrap();
    // the room is back: the SYN's retransmission gets in now
    n.run_for(3_000 * MS);
    assert_eq!(
        n.b.core.tcp_queued(l),
        2,
        "the two that were dropped are queued by their retransmissions"
    );
}

#[test]
fn a_backlog_of_one_queues_one_connection_and_drops_the_next_until_it_is_accepted() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 1, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(5 * MS);
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(100 * MS);
    assert_eq!(n.b.core.tcp_queued(l), 1);
    assert_eq!(n.b.core.counters().tcp_listen_overflow, 1);
    assert_eq!(
        n.b.core.counters().tcp_rst_sent,
        0,
        "dropped silently: the peer keeps trying"
    );
    n.b.post(l, 1, cfg()).unwrap();
    n.run_for(1_500 * MS);
    n.b.absorb();
    assert_eq!(
        n.b.core.tcp_queued(l),
        1,
        "the second one got in when room came"
    );
    assert_eq!(accepted(&n.b).len(), 1);
}

#[test]
fn a_post_takes_the_oldest_queued_connection_at_once_and_the_fin_comes_after_the_accept() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let c = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(5 * MS);
    n.a.core.tcp_write(c, b"bye");
    n.a.core.tcp_shutdown_write(c);
    n.run_for(50 * MS);
    assert_eq!(n.b.core.tcp_queued(l), 1);
    assert!(
        !has_event(&n.b, |e| matches!(e, TcpEvent::PeerFin { .. })),
        "a connection nobody has accepted tells nobody of its FIN"
    );
    n.b.post(l, 4, cfg()).unwrap();
    n.b.absorb();
    let order: Vec<&str> =
        n.b.events
            .iter()
            .filter_map(|e| match e {
                TcpEvent::Accepted { .. } => Some("accepted"),
                TcpEvent::PeerFin { .. } => Some("fin"),
                _ => None,
            })
            .collect();
    assert_eq!(order, ["accepted", "fin"]);
    let (_, b, _) = accepted(&n.b)[0];
    assert_eq!(n.b.core.tcp_readable(b), 3);
    n.b.core.tcp_check_indices().unwrap();
}

#[test]
fn admission_is_asked_at_the_syn_and_at_establishment() {
    let mut n = Net::clean();
    met(&mut n);
    n.b.core.set_conn_bytes(1000);
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    // the budget has the record and not the buffers
    n.b.gate.budget = Some(1000);
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(50 * MS);
    let conn =
        n.b.events
            .iter()
            .find_map(|e| match e {
                TcpEvent::Admitted {
                    conn, bytes: 1000, ..
                } => Some(*conn),
                _ => None,
            })
            .expect("the SYN's record was admitted");
    assert_eq!(n.b.core.tcp_info(conn).unwrap().state, State::SynReceived);
    let asked = n.b.gate.asked.clone();
    assert_eq!(asked[0], (l, 1000, Admit::Record), "the record, at the SYN");
    assert!(
        asked.len() >= 2 && asked[1].1 > 1000 && asked[1].2 == Admit::Buffers,
        "the buffers, at the last ACK: {asked:?}"
    );
    assert_eq!(
        n.b.core.tcp_half_open(l),
        1,
        "a refusal at establishment leaves SYN-RECEIVED"
    );
    assert_eq!(n.b.core.tcp_queued(l), 0);
    assert!(n.b.core.counters().tcp_listen_overflow >= 1);
    // the peer's ACK is ignored; the SYN-ACK gives up, and the record goes back with one Released
    n.run_for(9_000 * MS);
    assert_eq!(n.b.core.tcp_conn_count(), 0);
    let released: Vec<usize> =
        n.b.events
            .iter()
            .filter_map(|e| match e {
                TcpEvent::Released { conn: c, admitted } if *c == conn => Some(*admitted),
                _ => None,
            })
            .collect();
    assert_eq!(
        released,
        [1000],
        "one Released, carrying the record's bytes"
    );
    assert_eq!(n.b.gate.budget, Some(1000), "and the budget has it back");
    // with room for both, the same listener takes a connection and `Released` carries the sum
    n.b.gate.budget = Some(1_000_000);
    n.a.events.clear();
    n.b.events.clear();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(50 * MS);
    let bytes: Vec<usize> =
        n.b.events
            .iter()
            .filter_map(|e| match e {
                TcpEvent::Admitted { bytes, .. } => Some(*bytes),
                _ => None,
            })
            .collect();
    assert_eq!(bytes.len(), 2);
    assert_eq!(bytes[0], 1000);
    let c = n.b.core.tcp_charged_bytes(
        n.b.events
            .iter()
            .find_map(|e| match e {
                TcpEvent::Admitted { conn, .. } => Some(*conn),
                _ => None,
            })
            .unwrap(),
    );
    assert_eq!(bytes[1], c, "the buffers are charged at what they hold");
    assert_eq!(n.b.core.tcp_queued(l), 1);
}

#[test]
fn closing_a_listener_resets_its_queue_and_half_open() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let up: Vec<ConnId> = (0..2)
        .map(|_| {
            let c = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
            n.run_for(5 * MS);
            c
        })
        .collect();
    half_open(&mut n, 80, 1);
    assert_eq!((n.b.core.tcp_queued(l), n.b.core.tcp_half_open(l)), (2, 1));
    // (a connection an accept took is the owner's, and is left alone)
    let other = n.b.core.tcp_listen(None, 81).unwrap();
    let keep = n.a.core.tcp_connect(IP_B, 81, None, cfg(), n.now).unwrap();
    n.b.post(other, 1, cfg()).unwrap();
    n.run_for(5 * MS);
    n.b.core.tcp_close_listener(l);
    // (the half-open connection's RST is not heard by a peer still in SYN-SENT: it learns at its next SYN)
    n.run_for(1_500 * MS);
    assert_eq!(
        n.b.core.tcp_conn_count(),
        1,
        "only the accepted connection is left"
    );
    assert_eq!(n.b.core.tcp_listener_count(), 1);
    for c in up {
        assert!(
            n.a.events.iter().any(|e| matches!(
                e,
                TcpEvent::Reset { conn, reason: ResetReason::PeerReset } if *conn == c
            )),
            "an established peer was reset"
        );
    }
    assert!(
        has_event(&n.a, |e| matches!(
            e,
            TcpEvent::ConnectFailed {
                reason: FailReason::Refused,
                ..
            }
        )),
        "the peer of the half-open connection was refused"
    );
    assert_eq!(n.a.core.tcp_info(keep).unwrap().state, State::Established);
    assert_eq!(
        n.b.events
            .iter()
            .filter(|e| matches!(e, TcpEvent::Released { .. }))
            .count(),
        3
    );
    n.b.core.tcp_check_indices().unwrap();
}

/// Visits a call makes, for `unrelated` connections elsewhere: closing a listener that holds 3 half-open and 2 queued connections, and
/// closing one that holds none.
fn own_visits(unrelated: usize) -> (u64, u64) {
    let mut n = Net::clean();
    // the unrelated connections: established, on port 80 (accepted)
    let _ = many_connected(&mut n, unrelated);
    let l = n.b.core.tcp_listen(None, 82).unwrap();
    let posts = n.b.core.tcp_listen(None, 83).unwrap();
    for k in 0..2 {
        let _ = k;
        n.a.core.tcp_connect(IP_B, 82, None, cfg(), n.now).unwrap();
        n.run_for(5 * MS);
    }
    half_open(&mut n, 82, 3);
    assert_eq!((n.b.core.tcp_queued(l), n.b.core.tcp_half_open(l)), (2, 3));
    n.b.core.tcp_check_indices().unwrap();
    let v0 = n.b.core.tcp_visits();
    n.b.core.tcp_close_listener(l);
    let close = n.b.core.tcp_visits() - v0;
    let v0 = n.b.core.tcp_visits();
    n.b.core.tcp_close_listener(posts);
    let close_posts = n.b.core.tcp_visits() - v0;
    n.b.core.tcp_check_indices().unwrap();
    (close, close_posts)
}

#[test]
fn closing_a_listener_reads_only_its_own() {
    // Fails if it filters every connection: both sizes would add the unrelated ones.
    let small = own_visits(100);
    let big = own_visits(2_000);
    assert_eq!(small.0, 5, "a close reads the five of its own");
    assert_eq!(big.0, 5);
    assert_eq!((small.1, big.1), (0, 0), "a listener with none reads none");
}

/// The connections a host admitted since its events were last cleared, in order (each SYN's half-open record is the first admission).
fn admitted_ids(h: &Host) -> Vec<u32> {
    let mut v = vec![];
    for e in &h.events {
        if let TcpEvent::Admitted { conn, bytes, .. } = e {
            if *bytes == netcore::tcp_record_bytes() {
                v.push(*conn);
            }
        }
    }
    v
}

#[test]
fn the_ids_of_connections_never_wrap_into_a_live_one() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    // one connection exists, then the counter is brought to the end of its range
    let first = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    n.run_for(5 * MS);
    n.b.post(l, 1, cfg()).unwrap();
    n.b.absorb();
    let (_, held, _) = accepted(&n.b)[0];
    // (the connection `held` is live with a small id: the counter is put at the end of its range, and then onto `held` itself)
    n.b.core.tcp_set_next_id(u32::MAX);
    n.b.events.clear();
    for _ in 0..4 {
        n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
        n.run_for(5 * MS);
    }
    let mut ids = admitted_ids(&n.b);
    n.b.events.clear();
    n.b.core.tcp_set_next_id(held);
    for _ in 0..3 {
        n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
        n.run_for(5 * MS);
    }
    ids.extend(admitted_ids(&n.b));
    assert_eq!(ids.len(), 7, "every connection was admitted: {ids:?}");
    assert!(
        ids.contains(&u32::MAX),
        "the counter reached the end of its range: {ids:?}"
    );
    let mut seen = std::collections::BTreeSet::new();
    for id in &ids {
        assert!(seen.insert(*id), "an id was given twice: {ids:?}");
        assert_ne!(
            *id, held,
            "the live id {held} was given to another connection: {ids:?}"
        );
    }
    assert!(
        ids.iter().any(|&i| i < u32::MAX / 2),
        "the counter went past the end: {ids:?}"
    );
    let _ = first;
    n.b.core.tcp_check_indices().unwrap();
}

/// A SYN|ACK repeating the opening SYN's sequence number, with the right ACK, is taken as the peer's retransmission while the connection has
/// no rings: it does not finish the handshake, so the buffers are never skipped past the owner's admission (and a debug build never
/// panics on a connection with no rings that is established).
#[test]
fn a_forged_syn_ack_does_not_establish_a_connection_that_has_no_buffers() {
    use netwire::tcp::{ACK, SYN};
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 4, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    let syn = frames(&mut n.a, n.now);
    deliver(&mut n.b, &syn, n.now);
    let synack = frames(&mut n.b, n.now);
    deliver(&mut n.a, &synack, n.now);
    let ack = frames(&mut n.a, n.now)
        .pop()
        .expect("the handshake's last ACK");
    let e = netwire::eth::parse(&ack).unwrap();
    let ip = netwire::ipv4::parse(e.payload).unwrap();
    let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let forged = forged(&ack, t.seq.wrapping_sub(1), SYN | ACK);
    n.b.gate.asked.clear();
    n.b.core.ingress_with(&forged, n.now, &mut n.b.gate);
    assert_eq!(n.b.core.tcp_half_open(l), 1, "still half-open");
    assert_eq!(n.b.core.tcp_queued(l), 0);
    assert!(
        n.b.gate.asked.iter().all(|a| a.2 != Admit::Buffers),
        "no buffers were admitted for it"
    );
    // the real last ACK establishes it, with its buffers asked and admitted
    n.b.core.ingress_with(&ack, n.now, &mut n.b.gate);
    n.b.events.extend(n.b.core.take_tcp_events());
    assert_eq!(n.b.core.tcp_queued(l), 1);
    assert!(n.b.gate.asked.iter().any(|a| a.2 == Admit::Buffers));
    n.b.core.tcp_check_indices().unwrap();
}

#[test]
fn a_queued_connection_the_peer_resets_leaves_the_queue_and_the_rest_keep_their_order() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 8, cfg()).unwrap();
    let mut clients = vec![];
    for _ in 0..3 {
        clients.push(n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap());
        n.run_for(5 * MS);
    }
    assert_eq!(n.b.core.tcp_queued(l), 3);
    n.b.events.clear();
    n.a.core.tcp_abort(clients[1]);
    n.run_for(50 * MS);
    assert_eq!(
        n.b.core.tcp_queued(l),
        2,
        "the reset connection left the queue"
    );
    let released: Vec<usize> =
        n.b.events
            .iter()
            .filter_map(|e| match e {
                TcpEvent::Released { admitted, .. } => Some(*admitted),
                _ => None,
            })
            .collect();
    assert_eq!(
        released.len(),
        1,
        "one Released, carrying what was admitted"
    );
    assert!(released[0] > 0);
    n.b.post(l, 1, cfg()).unwrap();
    n.b.post(l, 2, cfg()).unwrap();
    n.b.absorb();
    let got = accepted(&n.b);
    assert_eq!(got.len(), 2);
    n.b.core.tcp_check_indices().unwrap();
}

/// A last ACK whose rings the heap cannot make (`provide_buffers` fails) gives the admitted buffers back: the owner's budget is whole,
/// the connection is still half-open, and nothing aborts. (The refund after `try_accept_unbuffered` fails has no test: that call makes
/// no allocation of any size, so no heap can refuse it; the branch is kept for a change that gives the record a heap row.)
#[test]
fn what_was_admitted_is_refunded_when_the_heap_cannot_build_what_it_paid_for() {
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 4, cfg()).unwrap();
    n.b.gate.budget = Some(1 << 20);
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    let syn = frames(&mut n.a, n.now);
    n.b.core.ingress_with(&syn[0], n.now, &mut n.b.gate);
    let synack = frames(&mut n.b, n.now);
    deliver(&mut n.a, &synack, n.now);
    let ack = frames(&mut n.a, n.now);
    let after_record = n.b.gate.budget;
    alloc_count::FAIL.with(|f| f.set(4096));
    n.b.core.ingress_with(&ack[0], n.now, &mut n.b.gate);
    alloc_count::FAIL.with(|f| f.set(0));
    assert_eq!(n.b.core.tcp_half_open(l), 1, "still half-open");
    assert_eq!(n.b.core.tcp_queued(l), 0);
    assert_eq!(n.b.gate.budget, after_record, "the buffers were refunded");
    assert_eq!(n.b.gate.refunds.len(), 1);
    n.b.core.tcp_check_indices().unwrap();
}

/// SKT2: the bit on a listener's channel equals "the accept queue is not empty" after every step of a random run, and each arrival raises it (even when it
/// is up). The run connects, takes connections (as `netd` does: look, then take), has clients reset connections while they wait, and lets time pass over a
/// link that loses and reorders.
#[test]
fn the_listeners_bit_is_up_exactly_while_a_connection_waits() {
    for seed in 0..40u64 {
        let faults = Faults {
            loss_pct: seed % 5,
            dup_pct: seed % 3,
            reorder_pct: seed % 4,
            min_delay: MS / 4,
            max_delay: 2 * MS,
            ..Faults::NONE
        };
        let mut n = Net::new(faults, seed);
        let mut rng = netsim::Rng::new(seed + 100);
        let l = n.b.core.tcp_listen_with(None, 80, 4, cfg()).unwrap();
        let mut bit = AcceptBit::new();
        let (mut arrivals, mut takes, mut clients) = (0usize, 0usize, vec![]);
        for step in 0..500 {
            n.b.events.clear();
            let what = rng.next_u64() % 8;
            let now = n.now;
            match what {
                0 | 1 if clients.len() < 30 => {
                    clients.extend(n.a.core.tcp_connect(IP_B, 80, None, cfg(), now).ok())
                }
                2 | 3 => {
                    if let Some(head) = n.b.core.tcp_queue_head(l) {
                        let (took, _, _) = n.b.core.tcp_accept(l, &cfg()).unwrap();
                        assert_eq!(took, head, "seed {seed} step {step}: the head was taken");
                        takes += 1;
                        let queued = n.b.core.tcp_queued(l);
                        let cleared = bit.settle(queued);
                        assert_eq!(cleared.is_some(), queued == 0, "seed {seed} step {step}");
                    } else {
                        assert!(
                            !bit.is_up(),
                            "seed {seed} step {step}: up with nothing queued"
                        );
                    }
                }
                4 if !clients.is_empty() => {
                    let c = clients[rng.next_u64() as usize % clients.len()];
                    n.a.core.tcp_abort(c);
                }
                _ => {
                    if !n.advance() {
                        n.now += MS;
                    }
                }
            }
            n.step();
            for e in
                n.b.core
                    .take_tcp_events()
                    .into_iter()
                    .chain(n.b.events.drain(..))
            {
                match e {
                    TcpEvent::Queued { listener } if listener == l => {
                        arrivals += 1;
                        assert_eq!(bit.arrival(), BitAction::Set, "each arrival raises the bit");
                    }
                    TcpEvent::Dequeued { listener } if listener == l => {
                        bit.settle(n.b.core.tcp_queued(l));
                    }
                    _ => {}
                }
            }
            assert_eq!(
                bit.is_up(),
                n.b.core.tcp_queued(l) > 0,
                "seed {seed} step {step}: the bit says {}, the queue holds {}",
                bit.is_up(),
                n.b.core.tcp_queued(l)
            );
        }
        assert!(
            arrivals > 0 && takes > 0,
            "seed {seed}: the run did nothing ({arrivals}, {takes})"
        );
    }
}

/// RFC 9293 3.10.7.3 and 3.10.7.4: a SYN-ACK (at the client) or a last ACK (at the server) that acknowledges the wrong number is
/// reset and changes nothing: the connect does not vanish and the half-open record stays, and both real segments still finish it.
#[test]
fn a_bad_ack_during_the_handshake_loses_neither_end() {
    use netwire::tcp::ACK;
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 4, cfg()).unwrap();
    let a = n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    let syn = frames(&mut n.a, n.now);
    deliver(&mut n.b, &syn, n.now);
    let synack = frames(&mut n.b, n.now).pop().expect("the SYN-ACK");
    let parse = |f: &[u8]| {
        let e = netwire::eth::parse(f).unwrap();
        let ip = netwire::ipv4::parse(e.payload).unwrap();
        let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
        (t.seq, t.ack, t.flags)
    };
    let (seq, ack, flags) = parse(&synack);
    let bad = forged_ack(&synack, seq, Some(ack.wrapping_add(7)), flags);
    deliver(&mut n.a, &[bad], n.now);
    let rst = frames(&mut n.a, n.now);
    assert_eq!(rst.len(), 1, "one reset");
    assert_eq!(parse(&rst[0]).0, ack.wrapping_add(7));
    assert!(n.a.events.is_empty(), "no event, not even Released");
    assert!(n.a.core.tcp_info(a).is_some());
    deliver(&mut n.a, &[synack], n.now);
    assert!(has_event(&n.a, |e| matches!(e, TcpEvent::Connected { .. })));
    let last = frames(&mut n.a, n.now)
        .pop()
        .expect("the handshake's last ACK");
    let (seq, ack, _) = parse(&last);
    let bad = forged_ack(&last, seq, Some(ack.wrapping_add(7)), ACK);
    deliver(&mut n.b, &[bad], n.now);
    assert_eq!(frames(&mut n.b, n.now).len(), 1, "one reset");
    assert_eq!(n.b.core.tcp_half_open(l), 1, "still half-open");
    deliver(&mut n.b, &[last], n.now);
    assert_eq!(n.b.core.tcp_queued(l), 1);
    n.b.core.tcp_check_indices().unwrap();
}

/// S9-SPEC (amendment 2026-12-29): the resets a bad ACK draws during a handshake are under the connection's own 10 a second, and
/// not under the limit of the resets for no connection.
#[test]
fn the_resets_for_bad_acks_in_a_handshake_are_limited_and_counted() {
    use netwire::tcp::ACK;
    let mut n = Net::clean();
    met(&mut n);
    let l = n.b.core.tcp_listen_with(None, 80, 4, cfg()).unwrap();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    let syn = frames(&mut n.a, n.now);
    deliver(&mut n.b, &syn, n.now);
    let synack = frames(&mut n.b, n.now);
    deliver(&mut n.a, &synack, n.now);
    let ack = frames(&mut n.a, n.now).pop().expect("the last ACK");
    let e = netwire::eth::parse(&ack).unwrap();
    let ip = netwire::ipv4::parse(e.payload).unwrap();
    let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    let bad = forged_ack(&ack, t.seq, Some(t.ack.wrapping_add(7)), ACK);
    // a SYN to a closed port: a segment for no connection, each time it is heard
    n.a.core.tcp_connect(IP_B, 9, None, cfg(), n.now).unwrap();
    let closed = frames(&mut n.a, n.now).pop().expect("a SYN");
    let flood = |h: &mut Host, f: &Vec<u8>, times: usize, now: Instant| {
        let mut sent = 0;
        for _ in 0..times {
            deliver(h, std::slice::from_ref(f), now);
            sent += frames(h, now).len();
        }
        sent
    };
    // neither limit uses up the other, whichever is used up first
    assert_eq!(flood(&mut n.b, &closed, 150, n.now), 100);
    assert_eq!(flood(&mut n.b, &bad, 300, n.now), 10);
    let later = n.now + 1_000 * MS;
    frames(&mut n.b, later); // (the SYN-ACK's own retransmission is due)
    assert_eq!(flood(&mut n.b, &bad, 300, later), 10);
    assert_eq!(flood(&mut n.b, &closed, 150, later), 100);
    let c = n.b.core.counters();
    assert_eq!((c.tcp_rst_sent, c.tcp_rst_rate_limited), (220, 680));
    assert_eq!(n.b.core.tcp_half_open(l), 1);
}

/// An abort's reset is not lost to a segment that arrives before the next poll.
#[test]
fn a_segment_heard_after_an_abort_does_not_lose_its_reset() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.b.core.tcp_write(b, b"late");
    let data = frames(&mut n.b, n.now);
    assert!(!data.is_empty());
    n.a.core.tcp_abort(a);
    deliver(&mut n.a, &data, n.now);
    let out = frames(&mut n.a, n.now);
    assert_eq!(out.len(), 1, "the reset");
    deliver(&mut n.b, &out, n.now);
    assert!(has_event(&n.b, |e| matches!(e, TcpEvent::Reset { .. })));
    assert!(n.a.core.tcp_info(a).is_none());
    n.a.core.tcp_check_indices().unwrap();
}

// ---- S9-SPEC 5.15: the per-stack counters that are sums over connections ----

/// The bare segment `f` became in `h`'s ingress, and what `h` sent for it.
fn answers(h: &mut Host, f: &[u8], now: Instant) -> usize {
    deliver(h, &[f.to_vec()], now);
    frames(h, now).len()
}

/// One frame with its TCP part, sequence number included.
fn seq_of(f: &[u8]) -> (u32, usize) {
    let e = netwire::eth::parse(f).unwrap();
    let ip = netwire::ipv4::parse(e.payload).unwrap();
    let t = netwire::tcp::parse(ip.payload, ip.header.src, ip.header.dst).unwrap();
    (t.seq, t.payload.len())
}

#[test]
fn challenge_acks_are_counted_across_all_connections_and_time_wait_records() {
    use netwire::tcp::{ACK, RST, SYN};
    let mut n = Net::clean();
    let l = n.b.core.tcp_listen(None, 80).unwrap();
    let mut ends = vec![];
    for i in 0..2u16 {
        n.b.post(l, u32::from(i), cfg()).unwrap();
        ends.push(
            n.a.core
                .tcp_connect(IP_B, 80, Some(31000 + i), cfg(), n.now)
                .unwrap(),
        );
        n.run_for(20 * MS);
    }
    assert_eq!(n.b.core.counters().tcp_challenge_ack, 0);
    // an in-window reset off RCV.NXT, to each
    for &a in &ends {
        assert_eq!(n.a.core.tcp_write(a, b"x"), 1);
        let f = frames(&mut n.a, n.now).pop().unwrap();
        deliver(&mut n.b, std::slice::from_ref(&f), n.now);
        frames(&mut n.b, n.now);
        let (seq, len) = seq_of(&f);
        let rst = forged(&f, seq.wrapping_add(len as u32 + 5), RST);
        assert_eq!(answers(&mut n.b, &rst, n.now), 1);
    }
    assert_eq!(n.b.core.counters().tcp_challenge_ack, 2);

    // a TIME-WAIT record's limited answers count too, and what the limit swallows does not
    let (mut n, fin, next) = a_record_and_the_fin();
    let syn = forged(&fin, next.wrapping_sub(100), SYN);
    n.now += 1_000 * MS;
    let sent: usize = (0..30).map(|_| answers(&mut n.a, &syn, n.now)).sum();
    assert_eq!(sent, 10);
    assert_eq!(n.a.core.counters().tcp_challenge_ack, 10);
    n.now += 1_000 * MS;
    let elsewhere = forged(&fin, next.wrapping_add(7), ACK);
    assert_eq!(answers(&mut n.a, &elsewhere, n.now), 1);
    assert_eq!(n.a.core.counters().tcp_challenge_ack, 11);
}

#[test]
fn a_syn_outside_the_window_of_a_synchronised_connection_is_a_counted_challenge_ack() {
    use netwire::tcp::SYN;
    let mut n = Net::clean();
    let (a, _) = connected(&mut n);
    assert_eq!(n.a.core.tcp_write(a, b"x"), 1);
    let f = frames(&mut n.a, n.now).pop().unwrap();
    let (seq, _) = seq_of(&f);
    let syn = forged(&f, seq.wrapping_sub(1000), SYN);
    assert_eq!(answers(&mut n.b, &syn, n.now), 1);
    assert_eq!(n.b.core.counters().tcp_challenge_ack, 1);
}

#[test]
fn segments_resets_delayed_acks_orphans_and_options_are_counted() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    n.run_for(50 * MS);
    let (ka, kb) = (n.a.core.counters().clone(), n.b.core.counters().clone());
    assert!(ka.tcp_segs_out >= 2 && kb.tcp_segs_out >= 1);
    assert_eq!(ka.tcp_segs_out, kb.tcp_segs_in);
    assert_eq!(kb.tcp_segs_out, ka.tcp_segs_in);
    // each end saw the other's window-scale offer, and nothing else
    assert_eq!((ka.tcp_options_seen, kb.tcp_options_seen), (1, 1));
    // enough small writes to leave quick ACKs: the last ones are acknowledged by the delayed-ACK timer
    let mut buf = [0u8; 64];
    for _ in 0..24 {
        n.a.core.tcp_write(a, b"tick");
        n.run_for(50 * MS);
        n.b.core.tcp_read(b, &mut buf);
    }
    assert!(n.b.core.counters().tcp_delayed_ack > 0);
    n.a.core.tcp_release(a, n.now);
    assert_eq!(n.a.core.counters().tcp_orphans, 1);
    n.a.core.tcp_abort(a);
    n.run_for(100 * MS);
    assert_eq!(n.b.core.counters().tcp_reset_received, 1);
    assert_eq!(n.a.core.counters().tcp_reset_received, 0);
}

#[test]
fn a_time_wait_record_ended_by_a_reset_counts_it() {
    let (mut n, fin, next) = a_record_and_the_fin();
    deliver(&mut n.a, &[forged(&fin, next, netwire::tcp::RST)], n.now);
    assert_eq!(n.a.core.counters().tcp_reset_received, 1);
}

#[test]
fn a_fast_retransmit_and_a_partial_ack_are_counted() {
    let mut n = Net::clean();
    let (a, b) = connected(&mut n);
    // some traffic first, to open the congestion window
    let mut buf = [0u8; 16 * 1024];
    for _ in 0..6 {
        n.a.core.tcp_write(a, &[1u8; 8 * 1460]);
        n.run_for(100 * MS);
        n.b.core.tcp_read(b, &mut buf);
        n.run_for(10 * MS);
    }
    assert_eq!(n.a.core.tcp_write(a, &[7u8; 8 * 1460]), 8 * 1460);
    let segs = frames(&mut n.a, n.now);
    assert!(segs.len() >= 6, "{} segments", segs.len());
    // the first and third are lost: each later one draws a duplicate ACK
    let mut acks = vec![];
    for (i, f) in segs.iter().enumerate() {
        if i != 0 && i != 2 {
            deliver(&mut n.b, std::slice::from_ref(f), n.now);
            acks.extend(frames(&mut n.b, n.now));
        }
    }
    deliver(&mut n.a, &acks, n.now);
    assert_eq!(n.a.core.counters().tcp_fast_retransmit, 1);
    let again = frames(&mut n.a, n.now);
    deliver(&mut n.b, &again[..1], n.now);
    let partial = frames(&mut n.b, n.now);
    deliver(&mut n.a, &partial, n.now);
    assert_eq!(n.a.core.counters().tcp_partial_ack, 1);
}

#[test]
fn a_persist_probe_and_a_retransmission_timeout_are_counted() {
    let mut n = Net::clean();
    let (a, _) = connected(&mut n);
    // b reads nothing: its window closes
    let data = vec![1u8; 64 * 1024];
    for _ in 0..8 {
        n.a.core.tcp_write(a, &data);
        n.run_for(1_000 * MS);
    }
    assert!(n.a.core.counters().tcp_persist_probe > 0);

    let mut n = Net::clean();
    let (a, _) = connected(&mut n);
    n.run_for(50 * MS);
    assert_eq!(n.a.core.tcp_write(a, b"lost"), 4);
    frames(&mut n.a, n.now);
    n.now += 5_000 * MS;
    frames(&mut n.a, n.now);
    assert_eq!(n.a.core.counters().tcp_retransmit_timeout, 1);
}

#[test]
fn a_connection_given_up_on_is_counted_as_timed_out() {
    let mut n = Net::clean();
    n.a.core.tcp_connect(IP_B, 80, None, cfg(), n.now).unwrap();
    for _ in 0..200 {
        frames(&mut n.a, n.now);
        n.a.absorb();
        if n.a.core.tcp_conn_count() == 0 {
            break;
        }
        n.now += 5_000 * MS;
    }
    assert_eq!(n.a.core.counters().tcp_timed_out, 1);
}
