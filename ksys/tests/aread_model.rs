//! AVR2 (OD416): the seeded model of read requests. Requests, supplies, failures, closes and steps in a random order over one pager VMO, against a reference that holds the VMO as a
//! byte array per page with a present bit; then one **end**: nothing, a shrink of the VMO (the waits for the pages it took end INVALID_ARGS), or the pager's death (every wait ends
//! PEER_CLOSED), or the VMO's destruction (every request not complete ends BAD_HANDLE). The bytes and outcomes agree with the reference; a request not complete waits for the first page of its range that is not supplied; every request is freed exactly once
//! and the ledger returns to where it began. 300 seeds (replay one: `SEED=n cargo test -p ksys --test aread_model`).
//! The tests run one at a time (they read the counters of `kcore::aread::stats`).
use abi::status::Status;
use ksys::pager::{end_waits, pager_shrunk};

mod common;
use common::aread_rig::*;

/// Every completed read is the reference's bytes or a status a failure, the shrink or the death gave; a request not complete waits for the first page of its range that is not
/// supplied; at the end every request is freed once and the ledger is where it began.
#[test]
fn a_seeded_model_of_requests_supplies_failures_closes_shrinks_and_deaths() {
    if let Ok(s) = std::env::var("SEED") {
        return model(s.parse().unwrap());
    }
    for seed in 1..=(if cfg!(miri) { 6 } else { 300 }) {
        model(seed);
    }
}

fn model(seed: u64) {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut rnd = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let mut w = world();
    const PAGES: u64 = 6;
    let (vmo, vh) = w.pager_vmo(PAGES);
    w.vmos.set_resizable(vmo);
    let srcs: Vec<u64> = (0..PAGES).map(|p| w.anon(1, 0x40 + p as u8).1).collect();
    let u0 = w.rusage();
    let rj = w.rj.1;
    let base = counters();
    let mut made = 0u64;
    let mut supplied = [false; PAGES as usize];
    let mut failed: Vec<Status> = vec![];
    // (request handle, record address, first byte, length)
    let mut reqs: Vec<(u64, usize, u64, u64)> = vec![];
    for _ in 0..60 {
        match rnd(7) {
            0 | 1 => {
                let off = rnd(PAGES * PAGE - 1);
                let len = 1 + rnd((PAGES * PAGE - off).min(3 * PAGE));
                let h = w.read_async([vh, off, len, rj, 0, 0]).unwrap();
                made += 1;
                reqs.push((h, w.live.last().unwrap().1, off, len));
            }
            2 | 3 => {
                let p = rnd(PAGES);
                if !supplied[p as usize] {
                    w.supply(vh, p, srcs[p as usize]);
                    supplied[p as usize] = true;
                }
            }
            4 => {
                let p = rnd(PAGES);
                if !supplied[p as usize] {
                    w.fail(vh, p, Status::TimedOut);
                    failed.push(Status::TimedOut);
                }
            }
            5 => {
                if !reqs.is_empty() {
                    let (h, ..) = reqs.remove(rnd(reqs.len() as u64) as usize);
                    w.close(h);
                }
            }
            _ => {
                let k = rnd(3) as usize;
                let mut left = k;
                w.run_steps(|n| {
                    left = left.wrapping_sub(1);
                    (rnd(n as u64)) as usize
                });
            }
        }
    }
    // the end: nothing, a shrink to `keep` pages, the pager's death, or the VMO's destruction
    let end = rnd(4);
    let keep = 1 + rnd(PAGES - 1);
    match end {
        1 => {
            w.vmos.set_size(&mut w.mm, &mut w.jobs, vmo, keep).unwrap();
            let vr = w.vmos_ref(vmo);
            let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
            let e = pager_shrunk(&mut mem, vr).unwrap();
            drop(mem);
            end_waits(&mut w.env, &e);
        }
        2 => w.destroy_pager(),
        3 => {
            // (half the seeds: a second reference, a region's, outlives the creator's: the first release ends nothing, the last, whichever path drops it, does)
            if rnd(2) == 0 {
                w.vmos.retain(vmo).unwrap();
                w.destroy_vmo(vmo);
                w.run_steps(|_| 0);
            }
            w.destroy_vmo(vmo)
        }
        _ => {}
    }
    w.run_steps(|_| 0);
    // every request left: complete with the reference's bytes or a failure status, or waiting for the first page of its range that is not supplied
    for &(h, addr, off, len) in &reqs {
        let st = w.state(addr);
        let first_missing = (off / PAGE..=(off + len - 1) / PAGE).find(|&p| !supplied[p as usize]);
        if st == abi::info::read_request::COMPLETE {
            let r = w.result(h, len).unwrap();
            let code = |s: Status| s.code() as i64 as u64;
            if r.outcome == code(Status::InvalidArgs) {
                assert_eq!(end, 1, "seed {seed}: INVALID_ARGS without a shrink");
                // (a step that read beyond the new size, or a wait for a page the shrink took)
                assert!(
                    off + len > keep * PAGE,
                    "seed {seed}: ended by the shrink with its range inside {keep} pages"
                );
                assert_eq!(r.actual, 0);
            } else if r.outcome == code(Status::BadHandle) {
                assert_eq!(
                    end, 3,
                    "seed {seed}: BAD_HANDLE without the VMO's destruction"
                );
                assert_eq!(r.actual, 0);
            } else if r.outcome == code(Status::PeerClosed) {
                assert_eq!(end, 2, "seed {seed}: PEER_CLOSED without a death");
                assert!(first_missing.is_some(), "seed {seed}");
                assert_eq!(r.actual, 0);
            } else if r.outcome == 0 {
                assert!(
                    first_missing.is_none(),
                    "seed {seed}: complete OK with a page missing"
                );
                for (i, b) in r.bytes.iter().enumerate() {
                    let page = (off + i as u64) / PAGE;
                    assert_eq!(*b, 0x40 + page as u8, "seed {seed}: byte {i}");
                }
            } else {
                assert_eq!(r.actual, 0);
                assert_eq!(
                    r.outcome,
                    Status::TimedOut.code() as i64 as u64,
                    "seed {seed}"
                );
                assert!(!failed.is_empty());
            }
        } else {
            assert_ne!(end, 2, "seed {seed}: a request outlived its pager's death");
            assert_ne!(end, 3, "seed {seed}: a request outlived its VMO");
            assert!(
                end != 1 || first_missing.is_some_and(|p| p < keep),
                "seed {seed}: a request waits for a page the shrink took"
            );
            assert_eq!(
                st,
                abi::info::read_request::REGISTERED,
                "seed {seed}: not left stepping"
            );
            let key = klock::waitlist::req_at(addr).node.key().1;
            assert_eq!(
                Some(key),
                first_missing,
                "seed {seed}: waits for the first missing page"
            );
        }
    }
    // (the ledger holds what the requests that are still open cost, exactly, before the closes: a credit made twice or not at all shows here. The buffer as the allocator holds it,
    // the record and the object as kernel bytes, one object each)
    let n = reqs.len() as u64;
    let held: u64 = reqs
        .iter()
        .map(|r| kcore::aread::buffer_bytes(r.3 as usize))
        .sum();
    let (u, d) = (w.rusage(), |a: u64, b: u64| a - b);
    assert_eq!(
        d(u.ipc_bytes, u0.ipc_bytes),
        held,
        "seed {seed}: the queued data charged is the open requests' buffers, to the byte"
    );
    assert_eq!(
        d(u.kernel_bytes, u0.kernel_bytes),
        n * (kcore::aread::record_bytes() + kcore::ipc::OBJECT_BYTES),
        "seed {seed}: the kernel bytes charged are the open requests' records and objects, to the byte"
    );
    assert_eq!(d(u.objects, u0.objects), n, "seed {seed}: one object each");
    for (h, ..) in reqs.drain(..) {
        w.close(h);
    }
    assert_eq!(w.waits(), 0, "seed {seed}");
    let now = counters();
    assert_eq!(
        now[3] - base[3],
        made,
        "seed {seed}: every request freed once"
    );
    let u = w.rusage();
    assert_eq!(
        (u.ipc_bytes, u.kernel_bytes, u.objects),
        (u0.ipc_bytes, u0.kernel_bytes, u0.objects),
        "seed {seed}: queued data, kernel bytes and objects are where they began"
    );
    assert_eq!(u, u0, "seed {seed}: the ledger is where it began");
    let _ = vmo;
}
