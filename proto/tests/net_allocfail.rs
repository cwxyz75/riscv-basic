//! FA10 (FA0, OD422): the network protocol's encoders and tables refuse with `NoMemory` and are left as they were. Every `encode_*_into` of `proto::net`
//! is swept with the N-th allocation failing (`failalloc`), and `HeldSocks`, `Parked` and `Ledger` run histories in which operations meet a failing
//! allocation, checked against a model (the maps of `net_accounts.rs` and `net_ledger.rs`).

use failalloc::{sweep_eq, SweepStats};
use falloc::{FVec, NoMemory};
use proto::net::{self as pn, HeldSocks, Parked, Pressure, QueryReply, Request};
use proto::netledger::{Charge, Ledger};
use std::collections::{BTreeMap, BTreeSet};
use svc::{AccountId, Accounts, Limits, ROOT};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn seeded() -> FVec<u8> {
    FVec::try_from_slice(&[0xaa, 0xbb, 0xcc]).unwrap()
}

/// A refusal leaves the buffer as it was, and the success appends the plain form's bytes.
fn sweep_into(
    want: Result<FVec<u8>, NoMemory>,
    mut op: impl FnMut(&mut FVec<u8>) -> Result<(), NoMemory>,
) {
    let want = want.unwrap();
    let mut ok = seeded();
    op(&mut ok).unwrap();
    assert_eq!(&ok[3..], &want[..]);
    let s: SweepStats = sweep_eq(seeded, &mut op, |b: &FVec<u8>| b.to_vec());
    assert!(
        s.points == 1 && s.refusals > 0,
        "one reservation, and a refusal is an answer: {s:?}"
    );
}

#[test]
fn every_encoder_is_all_or_nothing() {
    let payload = [7u8; 1400];
    let ip = [10, 0, 2, 2];
    let open = Request::Open {
        kind: pn::kind::TCP_LISTENER,
        local_port: 80,
        local_addr: [0; 4],
        oflags: 0,
        backlog: 5,
        snd_buf: 4096,
        rcv_buf: 8192,
    };
    let set = Request::SetConfig {
        addr: ip,
        mask: ip,
        gateway: ip,
        dns: ip,
    };
    for r in [
        Request::Info,
        open,
        set,
        Request::ClearConfig,
        Request::GetArp,
        Request::GetStats,
    ] {
        sweep_into(pn::encode_request(1, 0, &r), |b| {
            pn::encode_request_into(b, 1, 0, &r)
        });
    }
    sweep_into(pn::encode_reply(1, 2, &payload), |b| {
        pn::encode_reply_into(b, 1, 2, &payload)
    });
    let info = pn::Info {
        addr: ip,
        mask: ip,
        gateway: ip,
        dns: ip,
        mac: [1; 6],
        mtu: 1500,
        link: true,
        configured: true,
    };
    sweep_into(pn::encode_info(&info), |b| pn::encode_info_into(b, &info));
    sweep_into(pn::encode_open_reply(80, ip), |b| {
        pn::encode_open_reply_into(b, 80, ip)
    });
    sweep_into(pn::encode_send_udp(1, ip, 7, &payload), |b| {
        pn::encode_send_udp_into(b, 1, ip, 7, &payload)
    });
    sweep_into(pn::encode_send_echo(1, ip, 7, &payload), |b| {
        pn::encode_send_echo_into(b, 1, ip, 7, &payload)
    });
    sweep_into(pn::encode_connect(ip, 7, 1, 2), |b| {
        pn::encode_connect_into(b, ip, 7, 1, 2)
    });
    sweep_into(pn::encode_abort(), pn::encode_abort_into);
    sweep_into(pn::encode_set_option(1, 1), |b| {
        pn::encode_set_option_into(b, 1, 1)
    });
    sweep_into(pn::encode_query(true), |b| pn::encode_query_into(b, true));
    sweep_into(pn::encode_connect_udp(Some((ip, 7))), |b| {
        pn::encode_connect_udp_into(b, Some((ip, 7)))
    });
    sweep_into(pn::encode_watch_drain(), pn::encode_watch_drain_into);
    let q = QueryReply {
        state: 1,
        nodelay: true,
        linger_abort: true,
        local: (ip, 1),
        remote: (ip, 2),
        snd_buf: 3,
        rcv_buf: 4,
        error: 5,
        unacked: 7,
        unsent: 6,
    };
    sweep_into(pn::encode_query_reply(&q), |b| {
        pn::encode_query_reply_into(b, &q)
    });
    assert_eq!(
        &pn::query_reply_bytes(&q)[..],
        &pn::encode_query_reply(&q).unwrap()[..]
    );
    sweep_into(pn::encode_ep_reply(3, &payload), |b| {
        pn::encode_ep_reply_into(b, 3, &payload)
    });
    sweep_into(pn::encode_accept(1, 2), |b| pn::encode_accept_into(b, 1, 2));
    sweep_into(pn::encode_accept_reply((ip, 1), (ip, 2)), |b| {
        pn::encode_accept_reply_into(b, (ip, 1), (ip, 2))
    });
    sweep_into(pn::encode_recv(1, ip, 7, &payload), |b| {
        pn::encode_recv_into(b, 1, ip, 7, &payload)
    });
    sweep_into(pn::encode_echo_reply(1, ip, 7, 64, &payload), |b| {
        pn::encode_echo_reply_into(b, 1, ip, 7, 64, &payload)
    });
    sweep_into(pn::encode_notice(1, 2, 3), |b| {
        pn::encode_notice_into(b, 1, 2, 3)
    });
    let rows = [(ip, [1; 6], 9u32); 5];
    sweep_into(pn::encode_arp(&rows), |b| pn::encode_arp_into(b, &rows));
    let pairs = [(1u16, 2u64); 40];
    sweep_into(pn::encode_stats(&pairs), |b| {
        pn::encode_stats_into(b, &pairs)
    });
}

#[test]
fn a_reply_that_does_not_fit_is_the_header_alone_or_nothing() {
    let body = [7u8; 4096];
    let full = pn::try_encode_reply(9, 0, &body).unwrap();
    assert_eq!(full.len(), 8 + body.len());
    failalloc::start(1);
    failalloc::arm();
    let header = pn::try_encode_reply(9, 0, &body);
    let ep = pn::try_encode_reply(9, 0, &body);
    failalloc::disarm();
    failalloc::start(0);
    let header = header.expect("the header alone fits");
    assert_eq!(
        pn::decode_reply(&header),
        Some((9, pn::status::NO_MEMORY, &[][..]))
    );
    assert!(ep.is_some());
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let none = pn::try_encode_reply(9, 0, &body);
    let none_ep = pn::try_encode_ep_reply(0, &body);
    failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    assert!(none.is_none() && none_ep.is_none());
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Run `op` with its `n`-th allocation and every later one failing (0: none fails).
fn failing<T>(n: u64, op: impl FnOnce() -> T) -> T {
    failalloc::start(n as usize);
    failalloc::set_persist(true);
    failalloc::arm();
    let r = op();
    failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    r
}

fn held(h: &HeldSocks) -> (Vec<(u64, u64)>, Vec<u64>) {
    (h.iter().collect(), h.peers().collect())
}

#[test]
fn held_sockets_under_failing_allocations_match_the_model() {
    let mut refused = 0;
    for seed in 1..20u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut h = HeldSocks::new();
        let mut m: BTreeMap<u64, u64> = BTreeMap::new();
        for _ in 0..1500 {
            // (a socket and its pair: koids 2i and 2i+1 are each other's peer)
            let k = rng.below(600);
            let p = k ^ 1;
            let at = rng.below(4);
            if rng.below(4) == 0 {
                failing(1, || h.forget(k));
                m.remove(&k);
            } else {
                let want =
                    !(m.contains_key(&k) || m.values().any(|&v| v == k) || m.contains_key(&p));
                match failing(at, || h.admit(k, p)) {
                    Ok(got) => {
                        assert_eq!(got, want);
                        if got {
                            m.insert(k, p);
                        }
                    }
                    Err(NoMemory) => refused += 1,
                }
            }
            let got = held(&h);
            assert_eq!(got.0, m.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>());
            let mut peers: Vec<u64> = m.values().copied().collect();
            peers.sort_unstable();
            assert_eq!(got.1, peers);
        }
    }
    assert!(refused > 0, "some operation met a refused allocation");
}

#[test]
fn parked_wants_under_failing_allocations_match_the_model() {
    let mut refused = 0;
    for seed in 1..20u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut p = Parked::default();
        let mut m: BTreeMap<u32, u64> = BTreeMap::new();
        for _ in 0..1500 {
            let id = rng.below(400) as u32;
            let cost = rng.below(50);
            let at = rng.below(4);
            if rng.below(4) == 0 {
                failing(1, || p.unpark(id));
                m.remove(&id);
            } else {
                match failing(at, || p.park(id, cost)) {
                    Ok(()) => {
                        m.insert(id, cost);
                    }
                    Err(NoMemory) => refused += 1,
                }
            }
            let cheapest: BTreeSet<(u64, u32)> = m.iter().map(|(&i, &c)| (c, i)).collect();
            assert_eq!(p.len(), m.len());
            assert_eq!(p.cheapest(), cheapest.first().copied());
            assert_eq!(
                p.iter().collect::<Vec<_>>(),
                m.iter().map(|(&i, &c)| (i, c)).collect::<Vec<_>>()
            );
            assert_eq!(
                p.by_cost().collect::<Vec<_>>(),
                cheapest.into_iter().collect::<Vec<_>>()
            );
        }
    }
    assert!(refused > 0);
}

fn pool_limits(bytes: u64) -> Limits {
    Limits {
        stream_bytes: bytes,
        ..Limits::NONE
    }
}

type Rows = Vec<(u32, AccountId, u64, u64)>;

fn ledger_rows(l: &Ledger) -> Rows {
    l.iter()
        .map(|(i, c)| (i, c.account, c.buffers, c.held_over))
        .collect()
}

#[test]
fn a_ledger_under_failing_allocations_matches_the_model() {
    let mut refused = 0;
    for seed in 1..20u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut a = Accounts::new(pool_limits(1 << 40)).unwrap();
        let acc = a.open(ROOT, pool_limits(1 << 40)).unwrap();
        let mut pressure = Pressure::new(1 << 40);
        let mut l = Ledger::new();
        // the model: what each connection holds (buffers, held over)
        let mut m: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
        // admissions whose `admitted` or `refund` is still to come
        let mut owed: Vec<(u32, u64)> = vec![];
        let mut next = 0u32;
        for _ in 0..1500 {
            let at = rng.below(4);
            let used = a.stream_usage(ROOT).unwrap_or(0);
            match rng.below(6) {
                0 => {
                    let bytes = 1 + rng.below(100);
                    match failing(at, || {
                        l.admit(&mut a, &mut pressure, acc, bytes, false, true)
                    }) {
                        true => owed.push((next, bytes)),
                        false => {
                            refused += 1;
                            assert_eq!(a.stream_usage(ROOT).unwrap_or(0), used);
                        }
                    }
                    next += 1;
                }
                // the events of the admissions, later: recorded without an allocation that could fail, or given back
                1 if !owed.is_empty() => {
                    let (conn, bytes) = owed.remove(0);
                    if rng.below(8) == 0 {
                        l.refund(&mut a, &mut pressure, acc, bytes);
                    } else {
                        failing(1, || l.admitted(conn, acc, bytes));
                        m.insert(conn, (0, bytes));
                    }
                }
                // an active open: room first, then the insert
                2 => {
                    let bytes = 1 + rng.below(100);
                    let c = Charge {
                        account: acc,
                        buffers: bytes,
                        held_over: 0,
                    };
                    match failing(at, || l.insert(next, c)) {
                        Ok(()) => {
                            assert!(a.charge_stream(acc, bytes).is_ok());
                            m.insert(next, (bytes, 0));
                        }
                        Err(NoMemory) => refused += 1,
                    }
                    next += 1;
                }
                // room kept ahead of a connection
                3 => {
                    if failing(at, || l.reserve()).is_err() {
                        refused += 1;
                    }
                }
                _ if !m.is_empty() => {
                    let k = rng.below(m.len() as u64) as usize;
                    let conn = *m.keys().nth(k).unwrap();
                    assert_eq!(
                        failing(1, || l.released(&mut a, &mut pressure, conn)),
                        Some(acc)
                    );
                    m.remove(&conn);
                }
                _ => {}
            }
            assert_eq!(
                ledger_rows(&l),
                m.iter()
                    .map(|(&i, &(b, h))| (i, acc, b, h))
                    .collect::<Vec<_>>()
            );
            let total: u64 =
                m.values().map(|v| v.0 + v.1).sum::<u64>() + owed.iter().map(|o| o.1).sum::<u64>();
            assert_eq!(a.stream_usage(ROOT).unwrap_or(0), total);
        }
    }
    assert!(refused > 0);
}

/// A want is reported once, so it must not be lost for memory: with room made for every live connection (`Parked::fit`, as netd does when it
/// makes a connection's ledger row), no park, re-park or unpark allocates, whatever the history.
#[test]
fn parked_wants_with_room_made_for_them_never_refuse() {
    for seed in 1..20u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut p = Parked::default();
        // the live connections: each had room made for it when it was made
        let mut live: Vec<u32> = vec![];
        let mut next = 0u32;
        for step in 0..4000 {
            // (grow for a while, shrink for a while, so that chunks split and merge)
            let growing = (step / 500) % 2 == 0;
            match rng.below(4) {
                0 if growing || live.is_empty() => {
                    p.fit(live.len() + 1).unwrap();
                    live.push(next);
                    next += 1;
                }
                0 => {
                    let id = live.swap_remove(rng.below(live.len() as u64) as usize);
                    failing(1, || p.unpark(id));
                }
                _ if !live.is_empty() => {
                    let id = live[rng.below(live.len() as u64) as usize];
                    let cost = rng.below(1000);
                    assert_eq!(
                        failing(1, || p.park(id, cost)),
                        Ok(()),
                        "seed {seed} step {step}: {} live, {} parked",
                        live.len(),
                        p.len()
                    );
                }
                _ => {}
            }
        }
    }
}

#[test]
fn making_room_for_parked_wants_is_all_or_nothing() {
    let mut p = Parked::default();
    for i in 0..40 {
        p.park(i, u64::from(i)).unwrap();
    }
    assert_eq!(failing(1, || p.fit(4000)), Err(NoMemory));
    assert_eq!(p.len(), 40);
    assert_eq!(p.cheapest(), Some((0, 0)));
    p.fit(4000).unwrap();
}
