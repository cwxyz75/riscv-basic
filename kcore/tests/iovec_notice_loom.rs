//! ODV2: a vector's notice and acknowledgement are each **one take of the object's own lock** (`IrqObj::vector_notice`, `IrqObj::vector_ack`), so the file's enable
//! bit and the object's `fired` flag never disagree (IOMMU-SPEC D5: fired implies the enable bit is clear; not fired implies it is set once the file is armed).
//! A modelled file (an enable bit and a pending bit, as the kernel's `file_notice` and `file_arm` use them) is shared by two notices and an acknowledgement
//! that race; the object is behind a mutex as the registry's slot lock is.
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test iovec_notice_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test iovec_notice_loom --target-dir target/shuttle
//! and with `--features fault-notice-split-takes` (the check of `fired`, the file's bits and the fire in three takes), which must FAIL.
#![cfg(any(loom, shuttle))]
use kcore::ipc::{IrqObj, VectorRef};
use kcore::sync::{AtomicBool, Ordering};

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

struct File {
    enable: AtomicBool,
    pending: AtomicBool,
}

impl File {
    /// `kcore::iovec::file_notice`'s steps on the two bits.
    fn notice(&self) -> bool {
        self.enable.store(false, Ordering::SeqCst);
        if self.pending.swap(false, Ordering::SeqCst) {
            return true;
        }
        self.enable.store(true, Ordering::SeqCst);
        if self.pending.swap(false, Ordering::SeqCst) {
            self.enable.store(false, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// `kcore::iovec::file_arm`'s.
    fn arm(&self) -> bool {
        self.enable.store(true, Ordering::SeqCst);
        if self.pending.swap(false, Ordering::SeqCst) {
            self.enable.store(false, Ordering::SeqCst);
            return true;
        }
        false
    }
}

fn notice(obj: &Mutex<IrqObj>, f: &File) {
    if cfg!(feature = "fault-notice-split-takes") {
        // (the negative control: the check, the file's bits and the fire, three takes)
        let go = {
            let o = obj.lock().unwrap();
            o.vector == Some(V) && !o.fired
        };
        if go && f.notice() {
            let mut o = obj.lock().unwrap();
            o.claims += 1;
            o.fired = true;
        }
    } else {
        obj.lock().unwrap().vector_notice(V, || f.notice());
    }
}

fn ack(obj: &Mutex<IrqObj>, f: &File) {
    let _ = obj.lock().unwrap().vector_ack(V, || f.arm());
}

fn run() {
    let obj = Arc::new(Mutex::new(IrqObj {
        irq: 0,
        fired: false,
        claims: 0,
        vector: Some(V),
    }));
    // (armed, a message already pending)
    let f = Arc::new(File {
        enable: AtomicBool::new(true),
        pending: AtomicBool::new(true),
    });
    let (o1, f1) = (obj.clone(), f.clone());
    let a = thread::spawn(move || notice(&o1, &f1));
    let (o2, f2) = (obj.clone(), f.clone());
    let b = thread::spawn(move || {
        // (a second message arrives, then its notice)
        f2.pending.store(true, Ordering::SeqCst);
        notice(&o2, &f2);
    });
    let (o3, f3) = (obj.clone(), f.clone());
    let c = thread::spawn(move || ack(&o3, &f3));
    a.join().unwrap();
    b.join().unwrap();
    c.join().unwrap();
    let o = obj.lock().unwrap();
    if o.fired {
        assert!(
            !f.enable.load(Ordering::SeqCst),
            "D5: the object has fired and the file is still enabled"
        );
    }
}

#[cfg(loom)]
#[test]
fn a_notice_and_an_acknowledgement_are_one_take_each() {
    loom::model(run);
}

#[cfg(shuttle)]
#[test]
fn a_notice_and_an_acknowledgement_are_one_take_each() {
    shuttle::check_random(run, 5000);
}
