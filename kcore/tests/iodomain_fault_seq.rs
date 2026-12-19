//! ODV2 (P11): DEVICE_FAULT follows the fault ring with the ring and the object in different locks. The fault-queue interrupt adds a record under `IOMMU`
//! (`IoDomains::fault`, numbering it: `FaultOutcome::seq`) and raises the object's flag in a take of the object's lock (`IoDomainObj::fault_added`); `iodomain_fault_read`
//! looks at the ring under `IOMMU` (`IoDomains::fault_read`: `FaultRead::seen`, the records ever added; an empty ring answers `fault_seq`) and clears in a take of its
//! own (`IoDomainObj::fault_read_done`), which a raise numbered past `seen` keeps up. The kernel's own store, ring and object are driven by threads that take the two
//! locks in the order the kernel does (the model's `iommu` mutex, then the `obj` mutex, never together): two adders (a record each) and a reader (two reads), the ring
//! starting empty or with a record. **A record in the ring is never left with the flag clear**, and every record read is read once, in order. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iodomain_fault_seq --target-dir target/shuttle
//! The negative control (`fault-fault-clear-plain`: the clear ignores the numbers) must fail this.
#![cfg(shuttle)]

mod common;
mod iodomain_common;

use iodomain_common::*;
use iommucore::faultq::{FaultRecord, TransactionType};
use kcore::iodomain::{DomainId, IoDomains};
use kcore::ipc::IoDomainObj;
use kcore::job::JobId;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const DID: u32 = 4;

fn record(i: u64) -> FaultRecord {
    FaultRecord {
        cause: 1,
        ttype: TransactionType::UntranslatedRead,
        device_id: DID,
        pv: false,
        pid: 0,
        privileged: false,
        iotval: 0x1000 + i,
        iotval2: 0,
    }
}

/// The records an add made, in the order they were added; those a read took: no record is read twice or out of order.
fn add(store: &Mutex<IoDomains>, obj: &Mutex<IoDomainObj>, i: u64) {
    // (the fault-queue interrupt: the ring under `IOMMU`, then the raise in a take of the object's lock)
    let out = store.lock().unwrap().fault(record(i), 1, 1_000_000);
    obj.lock().unwrap().fault_added(out.seq);
}

fn read(store: &Mutex<IoDomains>, obj: &Mutex<IoDomainObj>, d: DomainId, got: &Mutex<Vec<u64>>) {
    // (`iodomain_fault_read`: the ring's look under `IOMMU`, then the clear in a take of the object's lock)
    let (more, seen) = {
        let mut s = store.lock().unwrap();
        match s.fault_read(d).unwrap() {
            Some(r) => {
                got.lock().unwrap().push(r.record.iotval);
                (r.more, r.seen)
            }
            None => (false, s.fault_seq(d)),
        }
    };
    obj.lock().unwrap().fault_read_done(more, seen);
}

fn run(start: u64) {
    let mem: &'static IoMem = Box::leak(Box::new(IoMem::new()));
    let mut w = World::with_frames(mem, false, 512, false);
    let d = ready(&mut w, DID, JobId::ROOT);
    let mut store = w.store;
    let mut o = IoDomainObj {
        domain: d.raw(),
        job: JobId::ROOT,
        fault: false,
        fault_seq: 0,
        destroyed: false,
        terminated: false,
    };
    let mut first = 0;
    if start > 0 {
        let out = store.fault(record(0), 0, 1_000_000);
        o.fault_added(out.seq);
        first = 1;
    }
    let (store, obj) = (Arc::new(Mutex::new(store)), Arc::new(Mutex::new(o)));
    let got = Arc::new(Mutex::new(Vec::new()));
    let adders: Vec<_> = (0..2)
        .map(|k| {
            let (s, o) = (store.clone(), obj.clone());
            thread::spawn(move || add(&s, &o, first + k))
        })
        .collect();
    let reader = {
        let (s, o, g) = (store.clone(), obj.clone(), got.clone());
        thread::spawn(move || {
            read(&s, &o, d, &g);
            thread::yield_now();
            read(&s, &o, d, &g);
        })
    };
    for a in adders {
        a.join().unwrap();
    }
    reader.join().unwrap();
    // what is left in the ring, read out (the model's own look, after every thread is done)
    let mut left = 0;
    while store.lock().unwrap().fault_read(d).unwrap().is_some() {
        left += 1;
    }
    let flag = obj.lock().unwrap().fault;
    assert!(
        left == 0 || flag,
        "{left} records in the ring and DEVICE_FAULT clear"
    );
    let got = got.lock().unwrap();
    let mut sorted = got.clone();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "a record was read twice: {got:?}");
}

/// Schedules known to show the planted fault (T346's scheme, OD160), run before the random search so that the negative control is caught on every run,
/// not on most: with a fresh random seed, 3000 schedules of each start missed it about one run in ten (CI 48914899641, and 4 of 40 local runs). Each seed
/// is one schedule of shuttle's random scheduler, the one a run that catches the fault prints as "failing seed", replayed with
/// `check_random_with_seed(.., seed, 1)`; without the fault they are a few more schedules of the search. A seed names a schedule of this model over this
/// code: when a change moves the schedules and the control is no longer caught (`scripts/neg_control.sh` says so), run the control's command with the
/// fault, take the new "failing seed" lines from its output and put them here.
const EMPTY_START: &[u64] = &[
    2578074124490403618,
    11905672969929322359,
    6890026903426121900,
];
const ONE_START: &[u64] = &[
    7292074555340374027,
    17481638042771721205,
    7812589996019792820,
    // (the same)
    4474428427976404875,
    5236650185173157367,
    79924533703144237,
    16066452353212726053,
    10719171262443524800,
];

fn known_schedules(start: u64, seeds: &[u64]) {
    for &seed in seeds {
        shuttle::check_random_with_seed(move || run(start), seed, 1);
    }
}

#[test]
fn the_flag_is_never_clear_with_a_record_in_the_ring() {
    known_schedules(0, EMPTY_START);
    known_schedules(1, ONE_START);
    shuttle::check_random(|| run(0), 3000);
    shuttle::check_random(|| run(1), 3000);
}
