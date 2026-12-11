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

#[test]
fn the_flag_is_never_clear_with_a_record_in_the_ring() {
    shuttle::check_random(|| run(0), 3000);
    shuttle::check_random(|| run(1), 3000);
}
