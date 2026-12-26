//! D32: two waiters with **different byte counts** on one socket end, one of them **capped at the end's mark**, while two writers send and one of them sets the end's low-water mark,
//! under loom and shuttle. The real `kcore` registry (observers, the stored word and fill, `socket_write_in`, `socket_set_watermark`) sits under one mutex, the object lock; a
//! condition variable stands for the scheduler. Waiter A waits for 300 bytes, waiter B for 1000 capped at the mark (`ObsKind::Count`, `CAPPED`: the threshold is `min(1000, mark)`
//! as the mark stands, 1 until it is set); writer 1 sends 150, writer 2 sets the mark to 250 and sends 150. Each waiter does what `object_wait_bytes` does: look at the object's
//! state as its own count sees it, register in the same section, sleep, and look again when told.
//!
//! **Whatever the interleaving: both are told (no thread is left asleep: the checkers find a state where every thread sleeps), neither is told before its own count is queued
//! (a wake of A with 299 queued, or of B with fewer than `min(1000, mark)`, is a spurious wake, judged in the section that woke it), and the end's mark is 250 at the end
//! whatever the waits did.**
//!
//! Negative control (must FAIL): feature `fault-wait-threshold-strict` (a count must be *passed*, not reached: with exactly 300 bytes sent, A sleeps for ever).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test wait_threshold_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test wait_threshold_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use abi::signals::READABLE;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KOwned};
use kcore::job::Jobs;
use kcore::object::ObjId;
use kcore::observe::{ObsKind, Via};

#[cfg(loom)]
use loom::{
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Condvar, Mutex},
    thread,
};

struct Objects {
    reg: KOwned,
    table: HandleTable,
    h: [Handle; 2],
    reader: ObjId,
    woken: [bool; 2],
    jobs: Jobs,
}

struct World {
    objs: Mutex<Objects>,
    told: Condvar,
}

/// Waiter A: 300 bytes. Waiter B: 1000 bytes **capped at the end's mark** (`CAPPED`): its threshold is `min(1000, mark)`, the mark as it stands (1 until the mark thread sets 250).
const COUNTS: [u64; 2] = [300, 1000 | kcore::object::CAPPED];

/// What a thread of the walk is told of the step it took: the threads its section woke, delivered after it, as the kernel's commit does.
fn deliver(w: &World, g: &mut Objects) {
    let n = g.reg.cx().take_notify();
    let queued = ipc::socket_info(&g.reg.reg, g.reader).unwrap().queued as usize;
    let mark = ipc::socket_info(&g.reg.reg, g.reader).unwrap().watermark as usize;
    for &t in n.threads.iter() {
        // (the section that woke it is this one, under the same lock: its own count, capped at the mark as it stands, is queued; a wake below it is a spurious wake)
        let need = COUNTS[t as usize - 1];
        let min = need as u32 as usize;
        let eff = if need & kcore::object::CAPPED != 0 {
            min.min(mark)
        } else {
            min
        };
        assert!(
            queued >= eff,
            "thread {t} (count {min}, capped {}) was woken with {queued} queued, mark {mark}",
            need & kcore::object::CAPPED != 0
        );
        g.woken[t as usize - 1] = true;
    }
    g.reg.cx().recycle_notify(n);
    assert_eq!(
        g.reg.reg.obs_lost(),
        0,
        "a wake found no room in the answer"
    );
    w.told.notify_all();
}

fn waiter(w: Arc<World>, i: usize) {
    let tid = i as u64 + 1;
    let n = COUNTS[i];
    let mut g = w.objs.lock().unwrap();
    loop {
        // the look at the object as this waiter's own count sees it, and the registration, in one section (PK1)
        let seen = ipc::signals_of_min(&g.reg.reg, &g.table, g.h[1], n).unwrap();
        if seen & READABLE != 0 {
            break;
        }
        let via = Via {
            table: g.table.id(),
            handle: g.h[1].0,
        };
        let obj = g.reader;
        assert!(g
            .reg
            .cx()
            .obs_register(tid, obj, ObsKind::Count(READABLE, n), via)
            .unwrap());
        // (the lock is let go: the thread sleeps until a section names it)
        while !g.woken[i] {
            g = w.told.wait(g).unwrap();
        }
        g.woken[i] = false;
        // told: its own count is queued (a wake below it is a spurious wake)
    }
}

fn writer(w: Arc<World>, set_mark: bool) {
    if set_mark {
        let mut g = w.objs.lock().unwrap();
        let Objects { reg, table, h, .. } = &mut *g;
        ipc::socket_set_watermark(&mut reg.cx(), table, h[1], 250).unwrap();
        deliver(&w, &mut g);
    }
    let mut g = w.objs.lock().unwrap();
    let Objects {
        reg,
        table,
        h,
        jobs,
        ..
    } = &mut *g;
    assert_eq!(
        ipc::socket_write_in(&mut reg.cx(), table, h[0], &[7u8; 150], 0, jobs),
        Ok(150)
    );
    deliver(&w, &mut g);
}

fn model() {
    let mut reg = KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(8);
    let (a, b) = ipc::socket_create(&mut reg.cx(), &mut table).unwrap();
    let reader = table.get(b).unwrap().obj;
    reg.cx().obs_admit(1).unwrap();
    reg.cx().obs_admit(2).unwrap();
    let w = Arc::new(World {
        objs: Mutex::new(Objects {
            reg,
            table,
            h: [a, b],
            reader,
            woken: [false; 2],
            jobs: Jobs::new(),
        }),
        told: Condvar::new(),
    });
    let mut ts = Vec::new();
    for i in 0..2 {
        let w = w.clone();
        ts.push(thread::spawn(move || waiter(w, i)));
    }
    for set_mark in [false, true] {
        let w = w.clone();
        ts.push(thread::spawn(move || writer(w, set_mark)));
    }
    for t in ts {
        t.join().unwrap();
    }
    let g = w.objs.lock().unwrap();
    g.reg.reg.obs_audit().unwrap();
    assert_eq!(g.reg.reg.obs_len(), 0, "every wait ended and left its list");
    assert_eq!(
        ipc::socket_info(&g.reg.reg, g.reader).unwrap().watermark,
        250,
        "no wait wrote the end's mark"
    );
}

fn explore() {
    #[cfg(loom)]
    {
        // (four threads and the main one, loom's limit of five)
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(model);
    }
    #[cfg(shuttle)]
    {
        shuttle::check_random(model, 3000);
        shuttle::check_pct(model, 3000, 3);
    }
}

#[test]
fn waiters_with_different_counts_are_each_told_at_their_own_count() {
    explore();
}
