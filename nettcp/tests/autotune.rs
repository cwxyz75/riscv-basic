//! OD411 (2): the decisions of buffer autotuning, which are the connection's (the grant is the adapter's): Linux's
//! `tcp_rcv_space_adjust` without timestamps for the receive side, `tcp_sndbuf_expand` for the send side.
mod common;
use common::{established, limiter, tuple_a, tuple_b, A, B, MS};
use nettcp::conn::{Config, Conn, Event, RateLimit};
use netwire::tcp::{self, Tcp};
use std::collections::VecDeque;

const RTT: u64 = 50 * MS;

/// `drain` without its guard against a runaway: a big window sends thousands of segments at once.
fn drain(c: &mut Conn, now: u64) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let mut buf = [0u8; 1600];
    while let Some(n) = c.poll(now, &mut buf) {
        out.push(buf[..n].to_vec());
    }
    out
}

fn cfg(snd: usize, snd_max: usize, rcv: usize, rcv_max: usize) -> Config {
    Config {
        snd_buf: snd,
        snd_buf_max: snd_max,
        rcv_buf: rcv,
        rcv_buf_max: rcv_max,
        ..Config::default()
    }
}

/// Two connections over a lossless wire with a fixed one-way delay, a millisecond clock, a writer on `a` and a reader on `b`.
struct Pair {
    a: Conn,
    b: Conn,
    wire: VecDeque<(u64, bool, Vec<u8>)>, // (arrival, to b?, bytes)
    now: u64,
    lim: RateLimit,
    delivered: u64,
    read_all: bool,
    write_all: bool,
    grant: bool,
}

impl Pair {
    fn new(ca: Config, cb: Config) -> Pair {
        let mut lim = limiter();
        let mut a = Conn::connect(tuple_a(), 100, ca, 0);
        let mut wire = VecDeque::new();
        for s in drain(&mut a, 0) {
            wire.push_back((RTT / 2, true, s));
        }
        let mut p = Pair {
            a,
            b: Conn::connect(tuple_b(), 1, cb, 0), // replaced when the SYN arrives
            wire,
            now: 0,
            lim: limiter(),
            delivered: 0,
            read_all: true,
            write_all: true,
            grant: false,
        };
        let _ = &mut lim;
        // the SYN reaches b: the listener's job
        let (_, _, syn) = p.wire.pop_front().unwrap();
        let parsed: Tcp = tcp::parse(&syn, A, B).unwrap();
        p.b = Conn::accept(tuple_b(), &parsed, 300, cb, 0);
        p.now = RTT / 2;
        p
    }

    fn step(&mut self) {
        // deliver what is due
        let mut i = 0;
        while i < self.wire.len() {
            if self.wire[i].0 <= self.now {
                let (_, to_b, bytes) = self.wire.remove(i).unwrap();
                let (c, from, to) = if to_b {
                    (&mut self.b, A, B)
                } else {
                    (&mut self.a, B, A)
                };
                let parsed = tcp::parse(&bytes, from, to).unwrap();
                c.on_segment(&parsed, self.now, &mut self.lim);
                // an ACK for each segment, as a link that spaces them out would draw
                for out in drain(c, self.now) {
                    self.wire.push_back((self.now + RTT / 2, !to_b, out));
                }
            } else {
                i += 1;
            }
        }
        if self.write_all {
            let space = self.a.send_space();
            if space > 0 {
                self.a.write(&vec![0x5a; space]);
            }
        }
        if self.read_all {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = self.b.read(&mut buf);
                if n == 0 {
                    break;
                }
                self.delivered += n as u64;
            }
        }
        for s in drain(&mut self.a, self.now) {
            self.wire.push_back((self.now + RTT / 2, true, s));
        }
        for s in drain(&mut self.b, self.now) {
            self.wire.push_back((self.now + RTT / 2, false, s));
        }
        if self.grant {
            if let Some((s, r)) = self.a.buffer_want() {
                self.a.grow(s, r);
            }
            if let Some((s, r)) = self.b.buffer_want() {
                self.b.grow(s, r);
            }
        }
        self.a.on_timer(self.now);
        self.b.on_timer(self.now);
        self.now += MS;
    }

    fn run(&mut self, dur: u64) {
        let end = self.now + dur;
        while self.now < end {
            self.step();
        }
    }
}

#[test]
fn a_reader_that_drains_at_once_makes_the_receive_want_rise_to_twice_what_arrives_per_rtt() {
    let big = 6 << 20;
    let mut p = Pair::new(
        cfg(4 << 20, 4 << 20, 128 * 1024, big),
        cfg(4 << 20, 4 << 20, 128 * 1024, big),
    );
    assert!(
        p.b.buffer_want().is_none(),
        "nothing is wanted at the start"
    );
    // without a grant R stays at 128 KiB: that much arrives each round trip
    let mut seen_want = 0;
    let start = p.delivered;
    for _ in 0..40 {
        p.run(RTT);
        if let Some((_, r)) = p.b.buffer_want() {
            seen_want = seen_want.max(r);
        }
    }
    let per_rtt = (p.delivered - start) / 40;
    assert!(
        (100_000..=131_072).contains(&per_rtt),
        "a window of 128 KiB a round trip is delivered: {per_rtt}"
    );
    assert!(
        seen_want >= 2 * per_rtt as usize,
        "the receiver wants at least twice what arrives per round trip: {seen_want} for {per_rtt}"
    );
    assert!(seen_want <= big, "never above rcv_buf_max");
    assert_eq!(p.b.rcv_buf_size(), 128 * 1024, "wants are not grants");
    // with grants it climbs to the cap and not past it
    p.grant = true;
    p.run(60 * RTT);
    assert_eq!(p.b.rcv_buf_size(), big, "autotuned to rcv_buf_max");
    assert_eq!(p.b.buffer_want().map(|w| w.1).filter(|&r| r > big), None);
}

#[test]
fn a_reader_that_never_reads_makes_no_want() {
    let mut p = Pair::new(
        cfg(1 << 20, 1 << 20, 128 * 1024, 6 << 20),
        cfg(1 << 20, 1 << 20, 128 * 1024, 6 << 20),
    );
    p.read_all = false;
    p.run(100 * RTT);
    assert_eq!(p.delivered, 0);
    assert!(p.b.readable() > 0, "data waits in R");
    assert!(p.b.buffer_want().is_none(), "{:?}", p.b.buffer_want());
}

#[test]
fn a_locked_buffer_never_wants() {
    // max == size is Linux's SOCK_RCVBUF_LOCK / SOCK_SNDBUF_LOCK: an explicit size is fixed
    let c = cfg(64 * 1024, 64 * 1024, 128 * 1024, 128 * 1024);
    let mut p = Pair::new(c, c);
    p.run(100 * RTT);
    assert!(p.delivered > 1_000_000);
    assert!(p.a.buffer_want().is_none() && p.b.buffer_want().is_none());
    // one direction locked, the other not
    let mut p = Pair::new(
        cfg(16 * 1024, 16 * 1024, 128 * 1024, 6 << 20),
        cfg(16 * 1024, 4 << 20, 128 * 1024, 128 * 1024),
    );
    p.run(100 * RTT);
    assert!(
        p.a.buffer_want().is_none_or(|w| w.0 == 16 * 1024),
        "a's send side is locked"
    );
    assert!(
        p.b.buffer_want().is_none_or(|w| w.1 == 128 * 1024),
        "b's receive side is locked"
    );
    // grow() on a locked direction is not applied beyond the max
    p.b.grow(1 << 30, 1 << 30);
    assert_eq!(p.b.rcv_buf_size(), 128 * 1024);
    assert_eq!(
        p.b.snd_buf_size(),
        4 << 20,
        "an unlocked direction is capped at its max"
    );
}

#[test]
fn the_send_want_follows_twice_the_congestion_window_while_cwnd_limited() {
    let mut p = Pair::new(
        cfg(16 * 1024, 4 << 20, 6 << 20, 6 << 20),
        cfg(16 * 1024, 16 * 1024, 6 << 20, 6 << 20),
    );
    let mss = 1460usize;
    assert!(p.a.buffer_want().is_none());
    let mut last = 0usize;
    let mut checked = 0;
    for _ in 0..30 {
        let cwnd_before = p.a.cwnd() as usize;
        p.run(RTT);
        if let Some((s, _)) = p.a.buffer_want() {
            let cwnd_now = p.a.cwnd() as usize;
            let lo = (2 * cwnd_before.max(10 * mss)).min(4 << 20);
            let hi = (2 * cwnd_now.max(10 * mss)).min(4 << 20);
            assert!(
                s >= lo && s <= hi,
                "want {s} outside [{lo}, {hi}] (cwnd {cwnd_before} to {cwnd_now})"
            );
            assert!(s >= last, "a want does not fall");
            last = s;
            checked += 1;
        }
    }
    assert!(checked > 3, "the want was reported as the window grew");
    assert!(last > 16 * 1024);
    // the first ACK of a fresh connection already asks for 20 segments' worth
    let mut p = Pair::new(
        cfg(16 * 1024, 4 << 20, 6 << 20, 6 << 20),
        cfg(16 * 1024, 16 * 1024, 6 << 20, 6 << 20),
    );
    let mut first = None;
    for _ in 0..300 {
        p.step();
        if let Some(w) = p.a.buffer_want() {
            first = Some(w.0);
            break;
        }
    }
    assert_eq!(
        first,
        Some(2 * 10 * mss),
        "twice the larger of the window and ten segments"
    );
}

#[test]
fn grow_applies_a_grant_and_never_shrinks() {
    let (mut a, _b) = established(cfg(16 * 1024, 1 << 20, 128 * 1024, 1 << 20), 100, 300);
    use nettcp::footprint::heap_footprint as fp;
    let before = a.charged_bytes();
    let cost = a.grow_cost(64 * 1024, 256 * 1024);
    let (added, refused) = a.grow(64 * 1024, 256 * 1024);
    assert!(!refused);
    assert_eq!(added, cost, "the grant added what it was said to cost");
    assert_eq!(a.charged_bytes(), before + cost);
    assert_eq!(
        (a.snd_buf_size(), a.rcv_buf_size()),
        (64 * 1024, 256 * 1024)
    );
    assert_eq!(
        a.charged_bytes(),
        before - fp(16 * 1024) - nettcp::reasm::Reasm::charge_of(128 * 1024, 127)
            + fp(64 * 1024)
            + nettcp::reasm::Reasm::charge_of(256 * 1024, 127),
        "the charge follows the size"
    );
    a.grow(1024, 1024);
    assert_eq!(
        (a.snd_buf_size(), a.rcv_buf_size()),
        (64 * 1024, 256 * 1024)
    );
    let _ = Event::Connected;
}
