//! D32 (the owner's decision of 2026-12-26): a wait or a port binding carries its own byte count, and the end's low-water mark (`socket_set_watermark`, `SO_RCVLOWAT`) is a
//! setting that no wait writes. Against a reference that knows only the bytes queued, who shut or closed, and each waiter's count.
//!
//! * **Each waiter is woken at its own count** (`ObsKind::Count`): random writes, reads, marks, shutdowns and closes on a pair; waiters with different counts, and one with no
//!   count, wait on the reader's end. After every step the threads woken are exactly those whose own predicate (`queued >= count`, or the stream has ended) now holds, none asleep
//!   has a true one (no lost wake, no wake-all-and-recheck), and the word each was matched with shows READABLE.
//! * **A binding with a count** is ready exactly as its own predicate says (level), and an EDGE one reports exactly the writes that leave its count reached and the crossings
//!   that are not writes (the stream's end, a read put back), whatever the end's mark is, while a binding with no count follows the mark.
//! * **No wait changes the end**: the mark the SOCKET topic reports is the one `socket_set_watermark` last set, after every step, with waiters and bindings made and given up.
//!
//! Mutation checks (by hand, once each): `Shown::for_min` taking the fill past the count (the negative control `fault-wait-threshold-strict`) fails
//! `each_waiter_is_woken_at_its_own_count`; dropping `|| (s.thr > 0 && shown.fill != s.fill)` from `settle_slot_in` fails `a_binding_with_a_count_is_ready_as_its_own_predicate_says`;
//! evaluating a `Count` waiter with the word alone (`ObsKind::Count(m, _) => word & m`) fails `each_waiter_is_woken_at_its_own_count`.
mod common;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::job::Jobs;
use kcore::object::ObjId;
use kcore::observe::{ObsKind, Via};
use std::collections::BTreeMap;

const READABLE: u32 = signals::READABLE;

struct World {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    h: [Handle; 2],
    jobs: Jobs,
}

impl World {
    fn new() -> World {
        let mut reg = kcore::ipc::KOwned::new();
        reg.cx().obs_enable().unwrap();
        let mut t = HandleTable::new(64);
        let h = ipc::socket_create(&mut reg.cx(), &mut t).unwrap();
        World {
            reg,
            t,
            h: [h.0, h.1],
            jobs: Jobs::new(),
        }
    }
    fn obj(&self, e: usize) -> ObjId {
        self.t.get(self.h[e]).unwrap().obj
    }
    fn word(&self, e: usize) -> u32 {
        ipc::signals_of(&self.reg.reg, &self.t, self.h[e]).unwrap()
    }
    fn write(&mut self, e: usize, n: usize) -> Result<usize, Status> {
        ipc::socket_write_in(
            &mut self.reg.cx(),
            &self.t,
            self.h[e],
            &vec![9u8; n],
            0,
            &mut self.jobs,
        )
    }
    fn read(&mut self, e: usize, n: usize) -> Result<Vec<u8>, Status> {
        ipc::socket_read_in(&mut self.reg.cx(), &self.t, self.h[e], n, &mut self.jobs)
    }
    fn mark(&mut self, e: usize, n: u64) {
        ipc::socket_set_watermark(&mut self.reg.cx(), &self.t, self.h[e], n).unwrap();
    }
    fn reported_mark(&self, e: usize) -> u64 {
        ipc::socket_info(&self.reg.reg, self.obj(e))
            .unwrap()
            .watermark
    }
    fn via(&self, e: usize) -> Via {
        Via {
            table: self.t.id(),
            handle: self.h[e].0,
        }
    }
}

const CAPPED: u64 = kcore::object::CAPPED;

/// Does a waiter with the count `need` (the count in the low 32 bits, `CAPPED` to cap it at the end's `mark`) hold: its threshold is `min(n, mark)` if capped.
fn want(need: u64, queued: usize, ended: bool, mark: usize) -> bool {
    let n = (need as u32) as usize;
    ready(
        queued,
        ended,
        if need & CAPPED != 0 { n.min(mark) } else { n },
    )
}

/// What a waiter with the count `n` is told for the reader `e`: bytes queued and a count met, or the stream ended with something queued.
fn ready(queued: usize, ended: bool, n: usize) -> bool {
    queued > 0 && (queued >= n || ended)
}

#[test]
fn each_waiter_is_woken_at_its_own_count() {
    let mut woken_total = 0usize;
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1);
        let mut w = World::new();
        let mut queued = [0usize; 2];
        let mut mark = [1usize; 2];
        let mut shut = [false; 2];
        let mut closed = [false; 2];
        // thread -> (end, the count with `CAPPED` or not: 0 is a waiter with none, which follows the end's mark)
        let mut blocked: BTreeMap<u64, (usize, u64)> = BTreeMap::new();
        for step in 0..STEPS {
            let e = (rng.next() % 2) as usize;
            let o = 1 - e;
            let what = format!("seed {seed} step {step}");
            match rng.next() % 9 {
                0..=2 if !closed[e] && !closed[o] && !shut[e] && queued[o] < 6000 => {
                    let n = 1 + (rng.next() % 200) as usize;
                    assert_eq!(w.write(e, n), Ok(n), "{what}: a write");
                    queued[o] += n;
                }
                3 | 4 if !closed[e] => {
                    let n = 1 + (rng.next() % 300) as usize;
                    if let Ok(got) = w.read(e, n) {
                        queued[e] -= got.len();
                    }
                }
                5 if !closed[e] => {
                    let m = [1u64, 2, 10, 100, 1000, 5000][(rng.next() % 6) as usize];
                    w.mark(e, m);
                    mark[e] = m as usize;
                }
                6 if !closed[e] => {
                    // (SC3: WRITE shuts this end's write side, READ the peer's, BOTH both; a READ with the peer closed changes nothing)
                    let how = [
                        abi::socket_shutdown_how::WRITE,
                        abi::socket_shutdown_how::READ,
                        abi::socket_shutdown_how::BOTH,
                    ][(rng.next() % 3) as usize];
                    ipc::socket_shutdown(&mut w.reg.cx(), &w.t, w.h[e], how).unwrap();
                    if how & abi::socket_shutdown_how::WRITE != 0 {
                        shut[e] = true;
                    }
                    if how & abi::socket_shutdown_how::READ != 0 && !closed[o] {
                        shut[o] = true;
                    }
                }
                7 if !closed[e] && rng.next().is_multiple_of(8) => {
                    w.t.close(&mut w.reg.cx(), w.h[e]).unwrap();
                    closed[e] = true;
                }
                // a thread waits on a reader's end: with a count of its own, or with none
                _ if !closed[e] => {
                    let n = [0u64, 1, 2, 10, 100, 250, 1000, 5000][(rng.next() % 8) as usize];
                    // (half of the counts are capped at the end's mark: `min(n, mark)`, a kernel's judgement of the mark as it stands)
                    let n = if n > 0 && rng.next().is_multiple_of(2) {
                        n | CAPPED
                    } else {
                        n
                    };
                    let ended = closed[o] || shut[o];
                    let holds = if n == 0 {
                        w.word(e) & READABLE != 0
                    } else {
                        want(n, queued[e], ended, mark[e])
                    };
                    let free = (1..=6u64).find(|t| !blocked.contains_key(t));
                    if let (false, Some(tid)) = (holds, free) {
                        w.reg.cx().obs_admit(tid).unwrap();
                        let kind = if n == 0 {
                            ObsKind::Mask(READABLE)
                        } else {
                            ObsKind::Count(READABLE, n)
                        };
                        let via = w.via(e);
                        let obj = w.obj(e);
                        assert!(
                            w.reg.cx().obs_register(tid, obj, kind, via).unwrap(),
                            "{what}: a wait whose predicate is false registers"
                        );
                        blocked.insert(tid, (e, n));
                    }
                }
                _ => {}
            }
            // the answer of the step: the threads it woke
            let note = w.reg.cx().take_notify();
            let woken: Vec<u64> = note.threads.iter().copied().collect();
            w.reg.cx().recycle_notify(note);
            for t in &woken {
                let (we, n) = blocked.remove(t).expect("a woken thread was blocked");
                let ended = closed[1 - we] || shut[1 - we];
                // (a closed end's own waiters are woken by its close: the handle is gone)
                if !closed[we] {
                    let ok = if n == 0 {
                        w.word(we) & READABLE != 0
                            || ended
                            || w.word(we) & signals::PEER_CLOSED != 0
                    } else {
                        want(n, queued[we], ended, mark[we])
                    };
                    assert!(
                        ok,
                        "{what}: thread {t} (end {we}, count {n}) woken with {} queued, mark {}, ended {ended}",
                        queued[we], mark[we]
                    );
                    let rec = w.reg.reg.obs_rec_of(*t).unwrap();
                    if let Some(word) = w.reg.reg.shared().obs_matched(rec) {
                        assert_ne!(word & READABLE, 0, "{what}: the word it was matched with");
                    }
                }
                woken_total += 1;
            }
            // every thread still asleep has a false predicate (no wake was lost)
            for (t, &(we, n)) in &blocked {
                if closed[we] {
                    continue;
                }
                let ended = closed[1 - we] || shut[1 - we];
                let holds = if n == 0 {
                    w.word(we) & READABLE != 0
                } else {
                    want(n, queued[we], ended, mark[we])
                };
                assert!(
                    !holds,
                    "{what}: thread {t} (end {we}, count {n}) was left asleep with {} queued, mark {}, ended {ended}",
                    queued[we], mark[we]
                );
            }
            // (SC3: the shut halves are in the word whichever call made them: WRITE or the peer's READ)
            for e in 0..2 {
                if !closed[e] {
                    let word = w.word(e);
                    assert_eq!(
                        word & signals::WRITE_SHUT != 0,
                        shut[e],
                        "{what}: end {e}: WRITE_SHUT"
                    );
                    assert!(
                        !shut[e] || word & signals::WRITABLE == 0,
                        "{what}: end {e}: a shut end is writable"
                    );
                }
            }
            // no wait wrote the end
            for e in 0..2 {
                if !closed[e] {
                    assert_eq!(w.reported_mark(e), mark[e] as u64, "{what}: end {e}'s mark");
                }
            }
            w.reg
                .reg
                .obs_audit()
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            // a thread gives up: its wait leaves nothing
            if rng.chance(10) {
                if let Some((&t, _)) = blocked.iter().next() {
                    assert!(w.reg.cx().obs_forget(t));
                    blocked.remove(&t);
                }
            }
        }
    }
    assert!(woken_total > 200, "the walk woke only {woken_total}");
}

#[test]
fn a_binding_with_a_count_is_ready_as_its_own_predicate_says() {
    let mut ready_seen = 0usize;
    let mut edges_seen = 0usize;
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1000);
        let mut w = World::new();
        let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
        // the reader is end 1: a binding with no count (key 1), a level one with a count (key 2), an EDGE one with a count (key 3) and a one-shot one (key 4)
        let n2 = [1u64, 3, 40, 150][(rng.next() % 4) as usize];
        let n3 = [1u64, 3, 40, 150][(rng.next() % 4) as usize];
        let n4 = [2u64, 60][(rng.next() % 2) as usize];
        let bind = |w: &mut World, key: u64, flags: u64, bytes: u64| {
            ipc::port_bind_counted_in(
                &mut w.reg.cx(),
                &w.t,
                port,
                w.h[1],
                u64::from(READABLE),
                key,
                (
                    flags
                        | if bytes != 0 {
                            abi::port_flags::BYTES
                        } else {
                            0
                        }
                        | if bytes & CAPPED != 0 {
                            abi::port_flags::CAPPED
                        } else {
                            0
                        },
                    bytes & 0xffff_ffff,
                ),
                &mut Jobs::new(),
            )
        };
        bind(&mut w, 1, 0, 0).unwrap();
        bind(&mut w, 2, 0, n2).unwrap();
        bind(&mut w, 3, abi::port_flags::EDGE, n3).unwrap();
        bind(&mut w, 4, abi::port_flags::ONESHOT, n4).unwrap();
        // (capped at the end's mark: a level one, key 5, and an EDGE one, key 6)
        let n5 = [2u64, 30, 400][(rng.next() % 3) as usize];
        let n6 = [2u64, 30, 400][(rng.next() % 3) as usize];
        bind(&mut w, 5, 0, n5 | CAPPED).unwrap();
        bind(&mut w, 6, abi::port_flags::EDGE, n6 | CAPPED).unwrap();
        let mut edge6 = false;
        let mut queued = 0usize;
        let mut mark = 1usize;
        let mut shut = false;
        let mut edge_pending = false;
        let mut one_armed = true;
        for step in 0..STEPS {
            let what = format!("seed {seed} step {step}");
            let was3 = ready(queued, shut, n3 as usize);
            let was6 = want(n6 | CAPPED, queued, shut, mark);
            let mut wrote = false;
            // (a read that took bytes claims the queue and commits it: READABLE falls and rises again, so what is left is asserted again, as it is for a binding with no count)
            let mut took = false;
            let op = rng.next() % 6;
            if std::env::var("TRACE").is_ok() {
                eprintln!("{what}: op {op} queued {queued} mark {mark} shut {shut} n3 {n3} pending {edge_pending}");
            }
            match op {
                0..=2 if !shut && queued < 6000 => {
                    let n = 1 + (rng.next() % 120) as usize;
                    assert_eq!(w.write(0, n), Ok(n), "{what}: a write");
                    queued += n;
                    wrote = true;
                }
                3 => {
                    let n = 1 + (rng.next() % 200) as usize;
                    if let Ok(got) = w.read(1, n) {
                        queued -= got.len();
                        took = true;
                    }
                }
                4 => {
                    let m = [1u64, 5, 100, 1000, 5000][(rng.next() % 5) as usize];
                    w.mark(1, m);
                    mark = m as usize;
                }
                5 if !shut && rng.next().is_multiple_of(5) => {
                    ipc::socket_shutdown(
                        &mut w.reg.cx(),
                        &w.t,
                        w.h[0],
                        abi::socket_shutdown_how::WRITE,
                    )
                    .unwrap();
                    shut = true;
                }
                _ => {}
            }
            // (EDGE with a count: a write or a read that leaves the count reached, or a crossing that is neither: the end of the stream)
            let now3 = ready(queued, shut, n3 as usize);
            if now3 && (wrote || took || !was3) {
                edge_pending = true;
            }
            let now6 = want(n6 | CAPPED, queued, shut, mark);
            if now6 && (wrote || took || !was6) {
                edge6 = true;
            }
            // what the port reports now (a level binding is reported each poll, so the poll's list is made of distinct keys)
            let got: Vec<(u64, u32)> =
                ipc::port_poll_many(&mut w.reg.cx(), &w.t, port, 16).unwrap();
            let keys: std::collections::BTreeSet<u64> = got.iter().map(|&(k, _)| k).collect();
            let want1 = ready(queued, shut, mark);
            let want2 = ready(queued, shut, n2 as usize);
            assert_eq!(
                keys.contains(&1),
                want1,
                "{what}: no count follows the mark {mark} ({queued} queued)"
            );
            assert_eq!(
                keys.contains(&2),
                want2,
                "{what}: count {n2} ({queued} queued)"
            );
            assert_eq!(
                keys.contains(&3),
                edge_pending,
                "{what}: edge count {n3} ({queued} queued)"
            );
            assert_eq!(
                keys.contains(&5),
                want(n5 | CAPPED, queued, shut, mark),
                "{what}: capped count {n5} at mark {mark} ({queued} queued)"
            );
            assert_eq!(
                keys.contains(&6),
                edge6,
                "{what}: capped edge count {n6} at mark {mark} ({queued} queued)"
            );
            let want4 = one_armed && ready(queued, shut, n4 as usize);
            assert_eq!(
                keys.contains(&4),
                want4,
                "{what}: one-shot count {n4} ({queued} queued)"
            );
            for &(k, observed) in &got {
                assert_ne!(
                    observed & READABLE,
                    0,
                    "{what}: key {k} observed {observed:#x}"
                );
            }
            if keys.contains(&6) {
                edge6 = false;
            }
            if keys.contains(&3) {
                edge_pending = false;
                edges_seen += 1;
            }
            if keys.contains(&4) {
                one_armed = false;
                // (re-armed at once half the time: a re-armed one-shot is ready again if its count is met)
                if rng.chance(50) {
                    ipc::port_rearm_in(&mut w.reg.cx(), &w.t, port, 4, &mut Jobs::new()).unwrap();
                    one_armed = true;
                }
            }
            ready_seen += usize::from(want2);
            assert_eq!(w.reported_mark(1), mark as u64, "{what}: the mark");
            ipc::audit_bound_index(&w.reg.reg).unwrap_or_else(|e| panic!("{what}: {e}"));
            w.reg
                .reg
                .obs_audit()
                .unwrap_or_else(|e| panic!("{what}: {e}"));
        }
    }
    assert!(
        ready_seen > 100 && edges_seen > 50,
        "{ready_seen} {edges_seen}"
    );
}

/// The errors a count has (SYSCALLS.md `port_bind`): a count of 0 or past `u32::MAX`, a mask without READABLE and an object that is not a socket end are refused, the
/// flag alone with a stray sixth word is not read, and a binding with a count shows the end's own mark nothing.
#[test]
fn a_count_is_checked_and_a_stray_sixth_word_is_not_read() {
    let mut w = World::new();
    let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    let ch = ipc::channel_create(&mut w.reg.cx(), &mut w.t).unwrap().0;
    let r = w.h[1];
    let bind = |w: &mut World, obj: Handle, mask: u32, key: u64, flags: u64, bytes: u64| {
        ipc::port_bind_counted_in(
            &mut w.reg.cx(),
            &w.t,
            port,
            obj,
            u64::from(mask),
            key,
            (flags, bytes),
            &mut Jobs::new(),
        )
    };
    let b = abi::port_flags::BYTES;
    assert_eq!(
        bind(&mut w, r, READABLE, 1, b, 0),
        Err(Status::InvalidArgs),
        "0 bytes"
    );
    assert_eq!(
        bind(&mut w, r, READABLE, 1, b, u64::from(u32::MAX) + 1),
        Err(Status::InvalidArgs),
        "past u32::MAX"
    );
    assert_eq!(
        bind(&mut w, r, signals::WRITABLE, 1, b, 4),
        Err(Status::InvalidArgs),
        "a mask without READABLE"
    );
    assert_eq!(
        bind(&mut w, ch, READABLE, 1, b, 4),
        Err(Status::WrongType),
        "a channel"
    );
    assert_eq!(
        bind(&mut w, r, READABLE, 1, 16 | b, 4),
        Err(Status::InvalidArgs),
        "an unknown flag"
    );
    // (the sixth word is read only with the flag)
    assert_eq!(bind(&mut w, r, READABLE, 1, 0, 0xdead_beef_dead), Ok(()));
    assert_eq!(bind(&mut w, r, READABLE, 2, b, u64::from(u32::MAX)), Ok(()));
    assert_eq!(w.reported_mark(1), 1);
    // the cap is a property of a count
    assert_eq!(
        bind(&mut w, r, READABLE, 3, abi::port_flags::CAPPED, 0),
        Err(Status::InvalidArgs),
        "CAPPED without BYTES"
    );
    assert_eq!(
        bind(&mut w, r, READABLE, 3, abi::port_flags::CAPPED, 7),
        Err(Status::InvalidArgs),
        "CAPPED with a stray count and no BYTES"
    );
    // the largest count is met only by the end of the stream
    w.write(0, 10).unwrap();
    let keys = |w: &mut World| -> Vec<u64> {
        let mut k: Vec<u64> = ipc::port_poll_many(&mut w.reg.cx(), &w.t, port, 8)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        k.sort_unstable();
        k.dedup();
        k
    };
    assert_eq!(
        keys(&mut w),
        vec![1],
        "10 bytes: the plain binding, not the count of u32::MAX"
    );
    ipc::socket_shutdown(
        &mut w.reg.cx(),
        &w.t,
        w.h[0],
        abi::socket_shutdown_how::WRITE,
    )
    .unwrap();
    assert_eq!(
        keys(&mut w),
        vec![1, 2],
        "the stream ended: what is queued is all there will be"
    );
}

/// Two waiters on one end with different counts, and a mark the end keeps through both: each is woken at its own count, in the same take as the write that makes it.
#[test]
fn two_waiters_with_different_counts_are_woken_one_at_a_time() {
    let mut w = World::new();
    w.mark(1, 4);
    let v = w.via(1);
    for (tid, kind) in [
        (1u64, ObsKind::Count(READABLE, 3)),
        (2, ObsKind::Count(READABLE, 8)),
        (3, ObsKind::Mask(READABLE)),
        (4, ObsKind::Count(READABLE, 8 | CAPPED)),
    ] {
        w.reg.cx().obs_admit(tid).unwrap();
        let obj = w.obj(1);
        assert!(w.reg.cx().obs_register(tid, obj, kind, v).unwrap());
    }
    let woken = |w: &mut World| {
        let note = w.reg.cx().take_notify();
        let mut t: Vec<u64> = note.threads.iter().copied().collect();
        w.reg.cx().recycle_notify(note);
        t.sort_unstable();
        t
    };
    w.write(0, 2).unwrap();
    assert_eq!(woken(&mut w), Vec::<u64>::new(), "2 bytes: nobody");
    w.write(0, 1).unwrap();
    assert_eq!(
        woken(&mut w),
        vec![1],
        "3 bytes: the count of 3, not the mark of 4"
    );
    w.write(0, 1).unwrap();
    assert_eq!(
        woken(&mut w),
        vec![3, 4],
        "4 bytes: the waiter with no count follows the mark, and a count of 8 capped at the mark is the mark's"
    );
    w.write(0, 4).unwrap();
    assert_eq!(woken(&mut w), vec![2], "8 bytes: the count of 8");
    assert_eq!(w.reported_mark(1), 4, "no wait touched the mark");
}

/// The arm "the peer's writes can go no further" for a count: a waiter whose count the queue can never hold is woken when the writer is stuck (a full queue), and a binding with the
/// same count is ready then, whatever the end's mark (the review's gap of D32).
#[test]
fn a_count_above_what_the_queue_holds_is_met_when_the_writer_is_stuck() {
    let mut w = World::new();
    ipc::socket_set_capacity(&mut w.reg.cx(), &w.t, w.h[1], 4096, 0).unwrap();
    let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    ipc::port_bind_counted_in(
        &mut w.reg.cx(),
        &w.t,
        port,
        w.h[1],
        u64::from(READABLE),
        9,
        (abi::port_flags::BYTES, 1 << 20),
        &mut Jobs::new(),
    )
    .unwrap();
    let v = w.via(1);
    let obj = w.obj(1);
    w.reg.cx().obs_admit(1).unwrap();
    assert!(w
        .reg
        .cx()
        .obs_register(1, obj, ObsKind::Count(READABLE, 1 << 20), v)
        .unwrap());
    let mut sent = 0usize;
    let mut woken = false;
    loop {
        match w.write(0, 1000) {
            Ok(n) => sent += n,
            Err(Status::ShouldWait) => break,
            Err(e) => panic!("{e:?}"),
        }
        assert!(sent < 1 << 20, "the queue never filled");
        let note = w.reg.cx().take_notify();
        let woke = note.threads.iter().count();
        w.reg.cx().recycle_notify(note);
        if woke > 0 {
            woken = true;
            // woken by the write that left the writer stuck, never before
            assert_eq!(w.write(0, 1000), Err(Status::ShouldWait), "{sent} queued");
            break;
        }
        assert!(
            ipc::port_poll_many(&mut w.reg.cx(), &w.t, port, 4)
                .unwrap()
                .is_empty(),
            "{sent} queued: a count of 1 MiB is not met"
        );
    }
    assert!(
        woken,
        "the write that left the writer stuck woke the waiter of 1 MiB"
    );
    assert!(w.word(1) & READABLE != 0);
    assert_eq!(
        ipc::port_poll_many(&mut w.reg.cx(), &w.t, port, 4).unwrap(),
        vec![(9, READABLE)],
        "the stuck writer meets the count of the binding"
    );
    assert_eq!(w.reported_mark(1), 1);
}

/// A capped count follows the end's mark as it stands: a mark lowered to what is queued ends the wait, and a mark above the count leaves the count alone.
#[test]
fn a_capped_count_is_judged_against_the_mark_as_it_stands() {
    let mut w = World::new();
    w.mark(1, 100);
    let v = w.via(1);
    let obj = w.obj(1);
    for (tid, n) in [(1u64, 50u64), (2, 8)] {
        w.reg.cx().obs_admit(tid).unwrap();
        assert!(w
            .reg
            .cx()
            .obs_register(tid, obj, ObsKind::Count(READABLE, n | CAPPED), v)
            .unwrap());
    }
    let woken = |w: &mut World| {
        let note = w.reg.cx().take_notify();
        let mut t: Vec<u64> = note.threads.iter().copied().collect();
        w.reg.cx().recycle_notify(note);
        t.sort_unstable();
        t
    };
    w.write(0, 7).unwrap();
    assert_eq!(
        woken(&mut w),
        Vec::<u64>::new(),
        "7 queued, mark 100: neither count (50, 8) is met"
    );
    w.write(0, 1).unwrap();
    assert_eq!(woken(&mut w), vec![2], "8 queued: min(8, 100) = 8");
    w.mark(1, 8);
    assert_eq!(
        woken(&mut w),
        vec![1],
        "the mark lowered to 8: min(50, 8) = 8 is queued"
    );
    assert_eq!(w.reported_mark(1), 8);
}
