//! FA11 (OD422): `Conn` refuses instead of aborting. The calls that make or grow buffers answer a refusal with the connection as it was
//! (swept, one failing allocation at a time and every one from there on), and the data path, the handshake's segments included, makes no
//! allocation at all.
mod common;

use common::*;
use nettcp::conn::{Config, Conn, State};
use netwire::tcp::{self, ACK, FIN, PSH, RST, SYN};

#[global_allocator]
static FAILING: failalloc::Failing = failalloc::Failing;

fn cfg() -> Config {
    Config {
        snd_buf: 16 * 1024,
        rcv_buf: 64 * 1024,
        snd_buf_max: 256 * 1024,
        rcv_buf_max: 1 << 20,
        ..Config::default()
    }
}

/// Everything a refusal must leave as it was that a caller can see.
fn state(c: &Conn) -> (State, usize, usize, usize, usize, usize, bool) {
    (
        c.state(),
        c.snd_buf_size(),
        c.rcv_buf_size(),
        c.unacked(),
        c.readable(),
        c.charged_bytes(),
        c.is_unbuffered(),
    )
}

/// The allocations `f` makes.
fn allocations(f: impl FnOnce()) -> usize {
    failalloc::start(0);
    failalloc::arm();
    f();
    failalloc::disarm()
}

fn syn_bytes() -> Vec<u8> {
    let mut a = Conn::connect(tuple_a(), 1000, cfg(), 0);
    let mut syn = out_segs(&mut a, 0).remove(0);
    syn.ws = Some(7);
    encode(&syn, A, B, 40000, 80)
}

#[test]
fn a_refused_open_answers_none_and_keeps_nothing() {
    let bytes = syn_bytes();
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let s = failalloc::sweep(
        || (),
        |()| Conn::try_connect(tuple_a(), 1, cfg(), 0).ok_or(()),
        |()| (),
        |_, _, _, _| {},
    );
    assert!(s.points >= 2 && s.refusals >= 2 * s.points, "{s:?}");
    let s = failalloc::sweep(
        || (),
        |()| Conn::try_accept(tuple_b(), &syn, 2, cfg(), 0).ok_or(()),
        |()| (),
        |_, _, _, _| {},
    );
    assert!(s.points >= 2 && s.refusals >= 2 * s.points, "{s:?}");
}

#[test]
fn a_half_open_record_allocates_nothing_and_a_refused_provide_changes_nothing() {
    let bytes = syn_bytes();
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let mut held = None;
    assert_eq!(
        allocations(|| held = Conn::try_accept_unbuffered(tuple_b(), &syn, 2, cfg(), 0)),
        0
    );
    assert!(held.is_some());
    let s = failalloc::sweep_eq(
        || Conn::try_accept_unbuffered(tuple_b(), &syn, 2, cfg(), 0).unwrap(),
        |c| {
            if c.provide_buffers() {
                Ok(())
            } else {
                Err(())
            }
        },
        state,
    );
    assert!(s.points >= 2 && s.refusals >= 2 * s.points, "{s:?}");
}

/// A grant grows each ring alone and all or nothing: after a refusal every ring is as it was or wholly grown, the bytes it holds are
/// there, and the connection can be grown again.
#[test]
fn a_refused_growth_leaves_each_ring_whole() {
    let make = || {
        let (mut a, mut b) = established(cfg(), 1000, 5000);
        let mut lim = limiter();
        // (three full segments: Nagle would hold a short tail)
        assert_eq!(a.write(&[7u8; 4380]), 4380);
        let segs = out_segs(&mut a, 0);
        // every other segment, so that the receiver holds ranges
        for s in segs.iter().skip(1) {
            feed(&mut b, s, 0, &mut lim);
        }
        (a, b, segs)
    };
    for n in 1.. {
        let mut reached = false;
        for persist in [false, true] {
            let (_, mut b, segs) = make();
            let (s0, r0) = (b.snd_buf_size(), b.rcv_buf_size());
            let before = b.charged_bytes();
            let (want_s, want_r) = (128 * 1024, 512 * 1024);
            let cost = b.grow_cost(want_s, want_r);
            failalloc::start(n);
            failalloc::set_persist(persist);
            failalloc::arm();
            let (gained, refused) = b.grow(want_s, want_r);
            let made = failalloc::disarm();
            failalloc::set_persist(false);
            failalloc::start(0);
            reached |= made >= n;
            assert_eq!(refused, made >= n, "allocation {n}");
            assert!([s0, want_s].contains(&b.snd_buf_size()));
            assert!([r0, want_r].contains(&b.rcv_buf_size()));
            assert_eq!(b.charged_bytes(), before + gained);
            assert!(gained <= cost);
            if refused {
                assert!(b.snd_buf_size() == s0 || b.rcv_buf_size() == r0);
            }
            assert!(!b.grow(want_s, want_r).1, "with memory back it grows");
            assert_eq!(b.charged_bytes(), before + cost);
            // the ranges survived: the missing first segment releases everything
            let mut lim = limiter();
            feed(&mut b, &segs[0], 0, &mut lim);
            assert_eq!(b.readable(), 4380, "allocation {n}");
        }
        if !reached {
            assert!(n > 2, "a growth allocates");
            break;
        }
    }
}

/// Feed `s` to `c` with every allocation counted and every one refused; then drain it the same way.
fn quiet(c: &mut Conn, s: &S, now: u64) -> Vec<Vec<u8>> {
    let (f, t) = (c.tuple.remote, c.tuple.local);
    let bytes = encode(s, f, t, c.tuple.rport, c.tuple.lport);
    let parsed = tcp::parse(&bytes, f, t).unwrap();
    let mut lim = limiter();
    let mut out = [[0u8; 1600]; 16];
    let mut lens = [0usize; 16];
    let mut count = 0;
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    c.on_segment(&parsed, now, &mut lim);
    while count < 16 {
        match c.poll(now, &mut out[count]) {
            Some(n) => lens[count] = n,
            None => break,
        }
        count += 1;
    }
    let _ = c.take_events();
    let made = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    assert_eq!(made, 0, "the data path allocates nothing: {s:?}");
    (0..count).map(|i| out[i][..lens[i]].to_vec()).collect()
}

fn from(c: &Conn, sent: &[Vec<u8>]) -> Vec<S> {
    sent.iter()
        .map(|b| decode(b, c.tuple.local, c.tuple.remote))
        .collect()
}

#[test]
fn the_handshake_data_and_out_of_order_data_allocate_nothing() {
    // the active side: its SYN, then the SYN-ACK
    let mut a = Conn::connect(tuple_a(), 1000, cfg(), 0);
    let mut buf = [0u8; 1600];
    let mut n = 0;
    assert_eq!(allocations(|| n = a.poll(0, &mut buf).unwrap()), 0, "a SYN");
    let syn = decode(&buf[..n], A, B);
    // the passive side: a half-open record, its SYN-ACK (and again on a repeated SYN), its rings, then the last ACK
    let bytes = encode(&syn, A, B, 40000, 80);
    let parsed = tcp::parse(&bytes, A, B).unwrap();
    let mut b = Conn::try_accept_unbuffered(tuple_b(), &parsed, 5000, cfg(), 0).unwrap();
    let sent = quiet(&mut b, &syn, 0);
    let synack = from(&b, &sent).remove(0);
    assert_eq!(synack.flags, SYN | ACK);
    assert!(synack.mss.is_some() && synack.ws.is_some());
    let sent = quiet(&mut a, &synack, 0);
    let ack = from(&a, &sent).remove(0);
    assert!(b.provide_buffers());
    quiet(&mut b, &ack, 0);
    assert_eq!(b.state(), State::Established);
    // data: out of order first (ranges are kept), past the bound's merges, then the hole
    let seg_at = |k: u32| seg(ACK | PSH, 1001 + k, 5001, 65535, &[k as u8; 10]);
    for k in [100u32, 300, 200, 500, 400, 110, 90, 290] {
        quiet(&mut b, &seg_at(k), 1);
    }
    for k in 0..200u32 {
        quiet(&mut b, &seg_at(1000 + 20 * (199 - k)), 1);
    }
    quiet(&mut b, &seg(ACK, 1001, 5001, 65535, &[9u8; 90]), 1);
    assert!(b.readable() >= 120);
    // the end: a FIN, then a reset
    let next = b.rcv_nxt();
    quiet(&mut b, &seg(ACK | FIN, next, 5001, 65535, &[]), 2);
    assert_eq!(b.state(), State::CloseWait);
    quiet(&mut b, &seg(RST, next.wrapping_add(1), 0, 0, &[]), 3);
    assert!(b.is_closed());
}

/// The events kept until the owner takes them are bounded: a connection's start, its peer's FIN and one end.
#[test]
fn the_events_waiting_never_exceed_their_bound() {
    let mut a = Conn::connect(tuple_a(), 1000, cfg(), 0);
    let syn = out_segs(&mut a, 0).remove(0);
    let bytes = encode(&syn, A, B, 40000, 80);
    let parsed = tcp::parse(&bytes, A, B).unwrap();
    let mut b = Conn::accept(tuple_b(), &parsed, 5000, cfg(), 0);
    out_segs(&mut b, 0);
    let mut lim = limiter();
    // the handshake's ACK carries the FIN; then every call that can end it, without the events being taken
    feed(&mut b, &seg(ACK | FIN, 1001, 5001, 65535, &[]), 0, &mut lim);
    for _ in 0..10 {
        b.abort();
        b.close();
        b.shutdown_write();
    }
    feed(&mut b, &seg(RST, 1002, 0, 0, &[]), 1, &mut lim);
    b.on_timer(u64::MAX / 2);
    b.abort();
    let ev = b.take_events();
    assert_eq!(ev.len(), 3, "{ev:?}");
    assert_eq!(b.take_events().len(), 0);
    // once taken, an abort is told again (the owner frees the connection on it)
    b.abort();
    assert_eq!(b.take_events().len(), 1);
}
