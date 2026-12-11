//! ODV2: a vector's notice and acknowledgement are each **one take of the object's own lock** (`IrqObj::vector_notice`, `IrqObj::vector_ack`), so the file's enable
//! bit and the object's `fired` flag never disagree (IOMMU-SPEC D5: fired implies the enable bit is clear; not fired implies it is set once the file is armed).
//! The file is the kernel's own (`kcore::iovec::file_notice`, `file_arm`, `ack_arm`: the `Mrif` file protocol of `iommucore`) over a memory of atomic words (every
//! access a scheduling point), shared by two messages with their notices and by acknowledgements that race (one thread acknowledges twice); the object is
//! behind a mutex as the registry's slot lock is.
//!
//! Properties, at every step and at the end:
//!   (1) D5: the object has fired exactly when the file is disabled (checked at the end, every thread done);
//!   (2) no bit lost: a message is never left pending with the object not fired (a message that came while the file was masked fires the object at the
//!       acknowledgement, or is taken by the notice that finds it), and the claims counted equal the fires made;
//!   (3) no double fire: the object fires at most once between two acknowledgements (counted under the object's lock, where the fire is made).
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test iovec_notice_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iovec_notice_loom --target-dir target/shuttle
//! Negative controls (each must FAIL, under both): `--features fault-notice-split-takes` (the check of `fired`, the file's bits and the fire in three takes: (1) and
//! (3)) and `--features fault-vector-no-repend` (an acknowledgement that enables the file and drops the message that came while it was masked: (2)).
#![cfg(any(loom, shuttle))]
use iommucore::PhysMem64;
use kcore::ipc::{IrqObj, VectorRef};
use kcore::sync::{AtomicU64, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

const V: VectorRef = VectorRef { n: 3, gen: 1 };
const FILE: u64 = 0;
const DATA: u16 = kcore::iodomain::VECTOR_DATA;

/// A file's 512 bytes as atomic words: every access of the kernel's file protocol is a step the checker can interleave.
struct Mem([AtomicU64; 64]);

impl Mem {
    fn new() -> Mem {
        Mem(core::array::from_fn(|_| AtomicU64::new(0)))
    }
    fn word(&self, pa: u64) -> &AtomicU64 {
        &self.0[usize::try_from(pa / 8).unwrap()]
    }
}

impl PhysMem64 for Mem {
    fn read(&self, pa: u64) -> u64 {
        self.word(pa).load(Ordering::SeqCst)
    }
    fn write(&self, pa: u64, value: u64) {
        self.word(pa).store(value, Ordering::SeqCst)
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        self.word(pa).fetch_or(bits, Ordering::SeqCst)
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        self.word(pa).fetch_and(bits, Ordering::SeqCst)
    }
}

fn file() -> iommucore::msi::Mrif {
    iommucore::msi::Mrif::new(FILE).unwrap()
}

/// A message arrives: its pending bit is set (the IOMMU's write to the file; the notice that follows if the file is enabled is the thread's own call).
fn message(m: &Mem) {
    m.fetch_or(FILE, 1 << DATA);
}

/// What the fires and acknowledgements have made of the object's flag, counted under the object's lock: the fires, and those not yet acknowledged.
struct Count {
    outstanding: AtomicU64,
    fires: AtomicU64,
}

impl Count {
    fn fired(&self) {
        self.fires.fetch_add(1, Ordering::SeqCst);
        let n = self.outstanding.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(
            n, 1,
            "(3) the object fired twice with no acknowledgement between"
        );
    }
}

fn notice(obj: &Mutex<IrqObj>, m: &Mem, c: &Count) {
    if cfg!(feature = "fault-notice-split-takes") {
        // (the negative control: the check, the file's bits and the fire, three takes)
        let go = {
            let o = obj.lock().unwrap();
            o.vector == Some(V) && !o.fired
        };
        if go && kcore::iovec::file_notice(m, FILE) {
            let mut o = obj.lock().unwrap();
            c.fired();
            o.claims += 1;
            o.fired = true;
        }
    } else {
        obj.lock().unwrap().vector_notice(V, || {
            let took = kcore::iovec::file_notice(m, FILE);
            if took {
                c.fired();
            }
            took
        });
    }
}

fn ack(obj: &Mutex<IrqObj>, m: &Mem, c: &Count) {
    let _ = obj.lock().unwrap().vector_ack(V, || {
        c.outstanding.fetch_sub(1, Ordering::SeqCst);
        let again = kcore::iovec::ack_arm(m, FILE);
        if again {
            c.fired();
        }
        again
    });
}

fn run() {
    let obj = Arc::new(Mutex::new(IrqObj {
        irq: 0,
        fired: false,
        claims: 0,
        vector: Some(V),
    }));
    // (armed, a message already pending)
    let m = Arc::new(Mem::new());
    file().enable(&*m, DATA).unwrap();
    message(&m);
    let c = Arc::new(Count {
        outstanding: AtomicU64::new(0),
        fires: AtomicU64::new(0),
    });
    let (o1, m1, c1) = (obj.clone(), m.clone(), c.clone());
    let a = thread::spawn(move || notice(&o1, &m1, &c1));
    let (o2, m2, c2) = (obj.clone(), m.clone(), c.clone());
    let b = thread::spawn(move || {
        // (a second message arrives, then its notice)
        message(&m2);
        notice(&o2, &m2, &c2);
    });
    let (o3, m3, c3) = (obj.clone(), m.clone(), c.clone());
    let d = thread::spawn(move || {
        // (the acknowledgement of whatever fired, twice)
        ack(&o3, &m3, &c3);
        ack(&o3, &m3, &c3);
    });
    a.join().unwrap();
    b.join().unwrap();
    d.join().unwrap();
    let o = obj.lock().unwrap();
    let enabled = file().is_enabled(&*m, DATA).unwrap();
    let pending = file().is_pending(&*m, DATA).unwrap();
    assert_eq!(
        o.fired, !enabled,
        "D5: the object's fired flag ({}) and the file's enable bit ({enabled}) disagree",
        o.fired
    );
    assert!(
        !(pending && !o.fired),
        "(2) a message is pending and the object has not fired: the bit was lost"
    );
    assert_eq!(
        o.claims,
        c.fires.load(Ordering::SeqCst),
        "(2) the claims counted are the fires made"
    );
    assert!(
        c.outstanding.load(Ordering::SeqCst) == u64::from(o.fired),
        "(3) the fires not acknowledged are the object's flag"
    );
}

#[cfg(loom)]
#[test]
fn a_notice_and_an_acknowledgement_are_one_take_each() {
    // (the file protocol's accesses are many: a bound of three preemptions, the depth at which these interleavings show, keeps the run to a minute or so)
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(run);
}

#[cfg(shuttle)]
#[test]
fn a_notice_and_an_acknowledgement_are_one_take_each() {
    shuttle::check_random(run, 5000);
}
