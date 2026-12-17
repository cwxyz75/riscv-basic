//! H9 and H19 of NET-SPEC 12.1: the network service's accounts (7.4; NET7 and NET13 as amended by OD411) against an independent
//! recomputation. No count bounds a connection; every connection is charged in bytes to an account with no limit of its own, and the
//! pool (the root) bounds them all; a growth of a connection's buffers is charged before it happens and refused (changing nothing) when
//! the pool is under pressure or has no room; every refund is exact.
use proto::net::{limits, Budget, HeldSocks, Pressure, HELD_SOCK_BYTES};
use svc::{Accounts, Limits, Refuse};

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
}

/// An account of a client of the stack: no limit of its own in anything netd charges (OD411): what the pool allows.
fn client_limits() -> Limits {
    Limits {
        conns: u32::MAX,
        held_bytes: 64 * 1024,
        inflight: 16,
        stream_bytes: u64::MAX,
        file_bytes: u32::MAX,
    }
}

/// The pool: the root, with the bytes of `Budget::pool` and no count.
fn pool_limits(pool: u64) -> Limits {
    Limits {
        conns: u32::MAX,
        held_bytes: 256 * 1024,
        inflight: 64,
        stream_bytes: pool,
        file_bytes: u32::MAX,
    }
}

/// netd's decision on a growth (`Netd::try_grow`): not under pressure, and the charge fits. Written here from the same words, not shared.
fn grant(a: &mut Accounts, p: &mut Pressure, account: svc::AccountId, delta: u64) -> bool {
    if p.is_on() {
        return false;
    }
    let ok = a.charge_stream(account, delta).is_ok();
    p.update(a.stream_usage(svc::ROOT).unwrap());
    ok
}

#[test]
fn the_budget_is_linuxs_figures_from_ram_and_the_job() {
    // the 256 MiB test machine, a job with room for everything: 3/32 of RAM, and ehash / 2 for the orphans and TIME-WAIT
    let ram = 256u64 << 20;
    let b = Budget::compute(ram, u64::MAX);
    assert_eq!(b.pool, 24 << 20);
    assert_eq!((b.ehash, b.max_orphans, b.max_tw), (2048, 1024, 1024));
    // a job with less room than that bounds the pool
    assert_eq!(Budget::compute(ram, 5 << 20).pool, 5 << 20);
    assert_eq!(
        Budget::compute(ram, 5 << 20).frames,
        (5 << 20) / 8,
        "frames: an eighth of the pool (NLIM4)"
    );
    // the room of a job is three quarters of its pages
    assert_eq!(Budget::room_of_pages(1024), 3 * 1024 * 1024);
    assert_eq!(Budget::room_of_pages(u64::MAX), u64::MAX);
    // RAM that is not a power of two rounds the hash up (Linux's roundup_pow_of_two)
    let b = Budget::compute(300 << 20, u64::MAX);
    assert_eq!((b.ehash, b.max_orphans), (4096, 2048));
    // a machine too small for one slot still keeps one orphan and one record
    let b = Budget::compute(64 * 1024, u64::MAX);
    assert_eq!((b.ehash, b.max_orphans, b.max_tw), (1, 1, 1));
}

#[test]
fn pressure_has_hysteresis_between_two_thirds_and_a_half() {
    for pool in [3u64, 1000, 1001, 24 << 20, (24 << 20) + 1] {
        let mut p = Pressure::new(pool);
        let mut on = false;
        // sweep the use up and down across the marks, checking each step against the definition
        let step = (pool / 997).max(1);
        let mut sweep: Vec<u64> = (0..=pool).step_by(step as usize).collect();
        sweep.push(pool);
        let back: Vec<u64> = sweep.iter().rev().copied().collect();
        for used in sweep.into_iter().chain(back) {
            if on {
                if 2 * u128::from(used) < u128::from(pool) {
                    on = false;
                }
            } else if 3 * u128::from(used) > 2 * u128::from(pool) {
                on = true;
            }
            assert_eq!(p.update(used), on, "pool {pool} used {used}");
        }
    }
}

#[test]
fn buffer_plans_are_linuxs() {
    use proto::net::{rcv_buf_plan, snd_buf_plan};
    assert_eq!(snd_buf_plan(0), (16_384, 4_194_304));
    assert_eq!(rcv_buf_plan(0), (131_072, 6_291_456));
    // an explicit size is clamped to [BUF_MIN, BUF_SET_MAX] and locked
    assert_eq!(snd_buf_plan(1), (4096, 4096));
    assert_eq!(rcv_buf_plan(65_536), (65_536, 65_536));
    assert_eq!(rcv_buf_plan(1_000_000), (212_992, 212_992));
    assert_eq!(limits::BUF_SET_MAX, 212_992);
}

#[test]
fn held_sockets_are_indexed() {
    let mut costs = vec![];
    for n in [100u64, 10_000] {
        let mut h = HeldSocks::new();
        // pairs (2i, 2i+1): admitting the first of each pair holds 2i with peer 2i+1
        let mut worst_admit = 0;
        for i in 0..n {
            let before = h.ops;
            assert!(h.admit(2 * i, 2 * i + 1), "pair {i}");
            worst_admit = worst_admit.max(h.ops - before);
        }
        assert_eq!(h.len() as u64, n);
        let mid = 2 * (n / 2);
        // the refusals: the same socket, the peer of one held, a socket whose peer is held
        for (koid, peer, why) in [
            (mid, 9_000_001, "the same socket"),
            (mid + 1, 9_000_002, "the peer of a held socket"),
            (9_000_003, mid, "a socket whose peer is held"),
        ] {
            let before = h.ops;
            assert!(!h.admit(koid, peer), "{why}");
            worst_admit = worst_admit.max(h.ops - before);
        }
        assert_eq!(h.len() as u64, n, "a refusal changes nothing");
        // forgetting frees both: the peer may be held again, and so may the socket
        let mut worst_forget = 0;
        let before = h.ops;
        h.forget(mid);
        worst_forget = worst_forget.max(h.ops - before);
        assert!(h.admit(mid + 1, mid), "the peer, after the forget");
        h.forget(mid + 1);
        assert!(h.admit(mid, mid + 1), "the socket again");
        // forgetting what is not held does nothing
        let before = h.ops;
        h.forget(77_777_777);
        worst_forget = worst_forget.max(h.ops - before);
        for i in 0..n {
            let before = h.ops;
            h.forget(2 * i);
            worst_forget = worst_forget.max(h.ops - before);
        }
        assert!(h.is_empty());
        assert!(
            worst_admit <= 5,
            "{n} pairs: an admit cost {worst_admit} map operations"
        );
        assert!(
            worst_forget <= 2,
            "{n} pairs: a forget cost {worst_forget} map operations"
        );
        costs.push((worst_admit, worst_forget));
    }
    assert_eq!(
        costs[0], costs[1],
        "the cost does not grow with the number held"
    );
    const { assert!(HELD_SOCK_BYTES > 24, "two slots") };
}

/// What the model tracks of one connection: whose account it is, what its stream and record cost, and the bytes it holds in buffers.
struct Conn {
    account: usize,
    fixed: u64,
    buffers: u64,
}

#[test]
fn random_histories_of_connect_grow_release_orphan_and_close_match_a_recount() {
    for seed in 1..100u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        // a pool of an odd size, so the pressure marks are not round
        let pool = 1_000_003 + rng.next() % 4_000_000;
        let mut a = Accounts::new(pool_limits(pool));
        let mut pressure = Budget::compute(256 << 20, pool).pressure();
        assert!(!pressure.is_on());
        let mut p_model = false;
        let mut accounts: Vec<Option<svc::AccountId>> = vec![];
        let mut conns: Vec<Option<Conn>> = vec![];
        for step in 0..2500 {
            match rng.next() % 8 {
                // a client arrives: an account with no limit of its own
                0 => {
                    let id = a
                        .open(&mut svc::Always, svc::ROOT, client_limits())
                        .unwrap();
                    accounts.push(Some(id));
                }
                // connect: the stream's fixed cost and its buffers, together, or nothing
                1..=3 if !accounts.is_empty() => {
                    let i = (rng.next() % accounts.len() as u64) as usize;
                    let Some(id) = accounts[i] else { continue };
                    let fixed = 1_000 + rng.next() % 3_000;
                    let buffers = 8_192 + rng.next() % 150_000;
                    let used: u64 = conns.iter().flatten().map(|c| c.fixed + c.buffers).sum();
                    let want_ok = used + fixed + buffers <= pool;
                    let got = a.charge_stream(id, fixed + buffers);
                    assert_eq!(got.is_ok(), want_ok, "seed {seed} step {step}: connect");
                    if want_ok {
                        conns.push(Some(Conn {
                            account: i,
                            fixed,
                            buffers,
                        }));
                    } else {
                        assert_eq!(got, Err(Refuse::Quota));
                    }
                    pressure.update(a.stream_usage(svc::ROOT).unwrap());
                }
                // grow: granted exactly when the pool is not under pressure and has room, else nothing changes
                4 | 5 if !conns.is_empty() => {
                    let k = (rng.next() % conns.len() as u64) as usize;
                    let Some(c) = &mut conns[k] else { continue };
                    let delta = 1 + rng.next() % 400_000;
                    let id = accounts[c.account].unwrap();
                    let total_before = a.stream_usage(svc::ROOT).unwrap();
                    let granted = grant(&mut a, &mut pressure, id, delta);
                    let want = !p_model && total_before + delta <= pool;
                    assert_eq!(granted, want, "seed {seed} step {step}: grow");
                    if granted {
                        c.buffers += delta;
                    } else {
                        assert_eq!(
                            a.stream_usage(svc::ROOT).unwrap(),
                            total_before,
                            "a refused growth charged nothing"
                        );
                    }
                }
                // release: the connection leaves the table (an orphan's end counts: it stayed charged until now)
                6 if !conns.is_empty() => {
                    let k = (rng.next() % conns.len() as u64) as usize;
                    if let Some(c) = conns[k].take() {
                        a.release_stream(accounts[c.account].unwrap(), c.fixed + c.buffers);
                        pressure.update(a.stream_usage(svc::ROOT).unwrap());
                    }
                }
                // an account is closed: only when nothing is charged to it (the last refund closes it in the stack)
                _ if !accounts.is_empty() => {
                    let i = (rng.next() % accounts.len() as u64) as usize;
                    let Some(id) = accounts[i] else { continue };
                    let holds = conns.iter().flatten().any(|c| c.account == i);
                    let r = a.close(id);
                    assert_eq!(r.is_ok(), !holds, "seed {seed} step {step}: close");
                    if r.is_ok() {
                        accounts[i] = None;
                    }
                }
                _ => {}
            }
            // the recount: every account and the pool from the history
            let total: u64 = conns.iter().flatten().map(|c| c.fixed + c.buffers).sum();
            assert!(
                total <= pool,
                "seed {seed} step {step}: the pool was exceeded"
            );
            assert_eq!(
                a.stream_usage(svc::ROOT),
                Ok(total),
                "seed {seed} step {step}: pool"
            );
            for (i, id) in accounts.iter().enumerate() {
                let Some(id) = id else { continue };
                let mine: u64 = conns
                    .iter()
                    .flatten()
                    .filter(|c| c.account == i)
                    .map(|c| c.fixed + c.buffers)
                    .sum();
                assert_eq!(
                    a.stream_usage(*id),
                    Ok(mine),
                    "seed {seed} step {step}: account {i}"
                );
            }
            // the model's own pressure, from the definition
            if p_model {
                if 2 * u128::from(total) < u128::from(pool) {
                    p_model = false;
                }
            } else if 3 * u128::from(total) > 2 * u128::from(pool) {
                p_model = true;
            }
            assert_eq!(
                pressure.is_on(),
                p_model,
                "seed {seed} step {step}: pressure"
            );
        }
        // everything let go: the pool is back to nothing
        for c in conns.iter_mut().filter_map(|c| c.take()) {
            a.release_stream(accounts[c.account].unwrap(), c.fixed + c.buffers);
        }
        assert_eq!(a.stream_usage(svc::ROOT), Ok(0), "seed {seed}");
        for id in accounts.into_iter().flatten() {
            assert_eq!(a.close(id), Ok(()));
        }
    }
}

/// There is no count: a hundred accounts of no limit of their own, and only the pool's bytes stop the next charge.
#[test]
fn no_account_has_a_count_and_the_pool_is_shared() {
    let pool = 1u64 << 20;
    let mut a = Accounts::new(pool_limits(pool));
    let mut ids = vec![];
    for _ in 0..100 {
        ids.push(
            a.open(&mut svc::Always, svc::ROOT, client_limits())
                .unwrap(),
        );
    }
    let each = 1_024;
    // one account alone may take the whole pool (no limit of its own)
    for _ in 0..pool / each {
        a.charge_stream(ids[0], each).unwrap();
    }
    assert_eq!(
        a.charge_stream(ids[0], 1),
        Err(Refuse::Quota),
        "the pool is full"
    );
    // the others see the same full pool
    assert_eq!(a.charge_stream(ids[99], 1), Err(Refuse::Quota));
    assert_eq!(a.stream_left(ids[99]), 0);
    // a refund by one is room for another
    a.release_stream(ids[0], each);
    assert_eq!(a.stream_left(ids[99]), each);
    a.charge_stream(ids[99], each).unwrap();
    assert_eq!(a.stream_usage(ids[99]), Ok(each));
}

#[test]
fn so_rcvbuf_stores_the_clamped_value_and_reports_twice_it() {
    use proto::net::{reported_buf, stored_buf};
    assert_eq!(
        reported_buf(0, limits::RCV_BUF_DEFAULT),
        131_072,
        "never set"
    );
    assert_eq!(
        reported_buf(0, limits::SND_BUF_DEFAULT),
        16_384,
        "never set"
    );
    assert_eq!(reported_buf(stored_buf(32_768), 131_072), 65_536);
    assert_eq!(reported_buf(stored_buf(1_000_000), 131_072), 425_984);
    assert_eq!(stored_buf(0), 4_096, "at least the minimum");
    assert_eq!(reported_buf(stored_buf(u32::MAX), 131_072), 425_984);
}

#[test]
fn a_parked_want_is_never_stuck_behind_a_dearer_one() {
    use proto::net::Parked;
    let mut p = Parked::default();
    p.park(1, 512 * 1024);
    p.park(2, 4096);
    p.park(3, 64 * 1024);
    assert_eq!(
        p.cheapest(),
        Some((4096, 2)),
        "the cheapest first, whatever its id"
    );
    p.park(2, 1 << 20); // (it wants more now)
    assert_eq!(p.cheapest(), Some((64 * 1024, 3)));
    p.unpark(3);
    p.unpark(3);
    assert_eq!(p.cheapest(), Some((512 * 1024, 1)));
    assert_eq!(p.len(), 2);
    p.unpark(1);
    p.unpark(2);
    assert!(p.is_empty() && p.cheapest().is_none());
    // many: still the cheapest, and the two maps agree
    for id in 0..10_000u32 {
        p.park(id, u64::from((id * 7919) % 10_007) + 1);
    }
    let (c, _) = p.cheapest().unwrap();
    assert_eq!(c, 1);
    assert_eq!(p.len(), 10_000);
}

/// NLIM3: the pages a stack's budget is taken from are the limit in force on its job less what its own job has used, and nothing else. This
/// is arithmetic and pins only that: it is a function of those two numbers (a restarted stack in a job of the same limit, with the same
/// use, reads the same budget whatever else is committed under the ancestors), saturating, and not larger than the limit. That the
/// kernel reports the same two numbers across a restart is shown by the suite's `net_streams_survive_a_stack_restart`, which compares the
/// pool before and after a restart of a stack in a job with a limit (`NETD_PAGES`); it is not shown here.
#[test]
fn the_budget_pages_are_the_limit_in_force_less_the_stacks_own_use() {
    let ram = 256u64 << 20;
    let pool_of = |pages: u64| Budget::compute(ram, Budget::room_of_pages(pages)).pool;
    assert_eq!(Budget::pages_for_budget(640, 90), 550);
    assert_eq!(
        pool_of(Budget::pages_for_budget(640, 90)),
        550 * 4096 / 4 * 3
    );
    assert_eq!(Budget::pages_for_budget(10, 90), 0, "saturating");
    assert_eq!(
        Budget::pages_for_budget(u64::MAX, 0),
        u64::MAX,
        "no limit: the machine's"
    );
    for limit in [1u64, 640, 1 << 20] {
        for own in [0u64, 1, 90, 1 << 21] {
            assert!(Budget::pages_for_budget(limit, own) <= limit);
        }
    }
    // with no limit below the RAM share the pool is Linux's tcp_mem[2], whatever the use
    assert_eq!(
        pool_of(Budget::pages_for_budget(1 << 40, 5000)),
        ram / 32 * 3
    );
}
