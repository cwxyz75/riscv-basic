//! OSP3, OD319; OSP5: an object slot that is freed is **not handed out again** until the store's epoch says no lock-free reader that began before the
//! free can still hold the object: a destruction gives the slot to the store's `retire_free` (the kernel's retires it through its epoch domain, and the
//! slot comes back to a hart's cache through `give_free` two epochs later). A stale id of the freed object fails at once whatever happens to the slot
//! (its generation moved on when the object went). The store here keeps retired slots in a limbo of its own until the test says the epoch passed.
//!
//! Also OSP5's lock-free creation with only `&Shared` (`Shared::create`): its admission stops `CREATE_SLACK` short of the cap and of the koids' end,
//! a refusal changes nothing, and the full path stays exact beside it.
use abi::status::Status;
use kcore::ipc::KObj;
use kcore::object::{Aux, ObjId, Object, QCell, Slot, SlotCells, SlotTickets};
use kcore::stdcells::StdCells;
use std::sync::{Arc, Mutex};

/// A store whose retired slots wait (as in the kernel's epoch bag) until `pass_epoch`.
struct Deferred {
    inner: StdCells<KObj>,
    limbo: Mutex<Vec<u32>>,
}

impl Deferred {
    fn new() -> Arc<Deferred> {
        Arc::new(Deferred {
            inner: StdCells::new(),
            limbo: Mutex::new(Vec::new()),
        })
    }

    fn waiting(&self) -> Vec<u32> {
        self.limbo.lock().unwrap().clone()
    }

    /// The epoch says no reader is left: every waiting slot is free again.
    fn pass_epoch(&self) {
        for i in std::mem::take(&mut *self.limbo.lock().unwrap()) {
            self.inner.give_free(i);
        }
    }
}

impl SlotCells<KObj> for Deferred {
    fn len(&self) -> usize {
        self.inner.len()
    }
    fn take_free(&self) -> Option<u32> {
        self.inner.take_free()
    }
    fn give_free(&self, i: u32) {
        self.inner.give_free(i)
    }
    fn retire_free(&self, i: u32) {
        self.limbo.lock().unwrap().push(i);
    }
    fn chunks(&self) -> usize {
        self.inner.chunks()
    }
    fn published(&self, i: u32) -> Option<u64> {
        self.inner.published(i)
    }
    fn publish(&self, i: u32, gen: u64, live: bool) {
        self.inner.publish(i, gen, live)
    }
    fn mark(&self, i: u32) -> u64 {
        self.inner.mark(i)
    }
    fn swap_mark(&self, i: u32, m: u64) -> u64 {
        self.inner.swap_mark(i, m)
    }
    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool {
        self.inner.cas_mark(i, cur, new)
    }
    fn aux(&self, i: u32, f: &mut dyn FnMut(&Aux)) {
        self.inner.aux(i, f)
    }
    fn with(&self, i: u32, f: &mut dyn FnMut(&mut Slot<KObj>)) {
        self.inner.with(i, f)
    }
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<KObj>, &mut Slot<KObj>)) {
        self.inner.with2(lo, hi, f)
    }
    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<<KObj as Object>::Q>)) {
        self.inner.with_qcell(i, f)
    }
}

fn deferred() -> (kcore::ipc::KOwned, Arc<Deferred>) {
    let d = Deferred::new();
    (
        kcore::ipc::KOwned::with(kcore::object::Registry::with_cells(d.clone())),
        d,
    )
}

fn index(id: ObjId) -> u64 {
    id.to_words()[0]
}

#[test]
fn a_freed_slot_waits_for_the_epoch_and_is_reused_only_after_it() {
    let (mut reg, d) = deferred();
    let a = reg
        .cx()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    reg.cx().release(a);
    drop(reg.cx().take_cleanups());
    assert!(!reg.cx().is_alive(a), "the object is gone at once");
    assert_eq!(d.waiting(), [index(a) as u32], "its slot is retired");
    assert_eq!(reg.cx().live(), 0);
    // (new objects take other slots while it waits)
    let b = reg
        .cx()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 2, uid: 2 }, 0));
    assert_ne!(
        index(a),
        index(b),
        "the slot was handed out while it waited"
    );
    d.pass_epoch();
    let c = reg
        .cx()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 3, uid: 3 }, 0));
    assert_eq!(index(c), index(a), "the slot is reused after the epoch");
    assert_ne!(c, a, "with a newer generation");
    assert!(
        !reg.cx().is_alive(a),
        "the stale id of the old object stays dead"
    );
    assert!(reg.cx().is_alive(c) && reg.cx().is_alive(b));
}

#[test]
fn with_no_epoch_a_freed_slot_is_reused_at_once() {
    // (the host's store gives a retired slot back at once: one thread of control, no lock-free reader)
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let a = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    reg.release(a);
    drop(reg.take_cleanups());
    let b = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 2, uid: 2 }, 0));
    assert_eq!(index(a), index(b));
    assert!(!reg.is_alive(a));
}

#[test]
fn a_sweep_that_frees_an_object_retires_its_slot_too() {
    let (mut reg, d) = deferred();
    let a = reg
        .cx()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    // (no handle holds it: the sweep finds it unreachable)
    assert_eq!(reg.sweep(&[]), 1);
    drop(reg.cx().take_cleanups());
    assert!(!reg.cx().is_alive(a));
    assert_eq!(d.waiting(), [index(a) as u32]);
}

#[test]
fn slots_waiting_for_the_epoch_do_not_stop_creations() {
    // (OSP3 review, OSP5: a slot in the epoch's bag is not live and not free; new slots are made meanwhile, and the room for each creation is the
    // call's ticket, which `reserve_for` takes)
    let (mut reg, d) = deferred();
    for round in 0..300u64 {
        let mut t = SlotTickets::new();
        reg.cx().reserve_for(&mut t, 1).unwrap();
        assert_eq!(t.len(), 1, "a slot is the call's for the creation");
        let id = reg.cx().create_charged(
            &mut t,
            KObj::Vmo(
                kcore::aspace::VmoRef {
                    id: round,
                    uid: round,
                },
                0,
            ),
            None,
        );
        reg.cx().release(id);
        drop(reg.cx().take_cleanups());
    }
    assert_eq!(d.waiting().len(), 300);
    d.pass_epoch();
    let id = reg
        .cx()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    assert!(reg.cx().is_alive(id));
    assert_eq!(reg.cx().live(), 1);
    assert_eq!(
        reg.cx().slot_count(),
        300,
        "the slots that came back are used before a new one is made"
    );
}

#[test]
fn a_promise_holds_its_slot_and_the_promised_creation_takes_it() {
    let (mut reg, _d) = deferred();
    let ticket = reg.cx().promise().unwrap();
    let made = reg.cx().slot_count();
    let id = reg.cx().create_promised(
        ticket,
        KObj::Vmo(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0),
        None,
    );
    assert!(reg.cx().is_alive(id));
    assert_eq!(reg.cx().slot_count(), made, "the creation made no slot");
    assert_eq!(reg.cx().koid(id), Some(ticket.koid()));
}

// ---- OSP5: the lock-free creation ----

#[test]
fn a_lock_free_creation_makes_a_live_object_with_a_new_koid() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let a = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    let shared = reg.shared().clone();
    let b = shared
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 2, uid: 2 }, 0), None)
        .unwrap();
    assert!(reg.is_alive(b) && b != a);
    assert_eq!(reg.live(), 2);
    assert_eq!(reg.koid(b), Some(reg.koid(a).unwrap() + 1));
    assert_eq!(reg.refs(b), Some(1));
    // its destruction is the registry's as any other's
    reg.release(b);
    drop(reg.take_cleanups());
    assert!(!reg.is_alive(b));
    assert_eq!(reg.live(), 1);
}

#[test]
fn a_creation_fills_the_cap_exactly_and_a_refusal_changes_nothing() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let reg = own_reg.cx();
    let cap = 3;
    reg.set_caps(cap, 1 << 20);
    let shared = reg.shared().clone();
    for v in 0..3 {
        shared
            .create(KObj::Vmo(kcore::aspace::VmoRef { id: v, uid: v }, 0), None)
            .unwrap();
    }
    let (live, koid, slots) = (reg.live(), reg.next_koid(), reg.slot_count());
    assert_eq!(
        shared.create(KObj::Vmo(kcore::aspace::VmoRef { id: 9, uid: 9 }, 0), None),
        Err(Status::NoMemory),
        "at the cap: exact, no slack"
    );
    let mut t = SlotTickets::new();
    assert_eq!(reg.reserve_for(&mut t, 1), Err(Status::NoMemory));
    assert!(t.is_empty());
    assert_eq!(
        (reg.live(), reg.next_koid(), reg.slot_count()),
        (live, koid, slots),
        "a refusal changes nothing"
    );
    assert_eq!(reg.admit(1), Err(Status::NoMemory));
}

#[test]
fn a_promise_lowers_the_lock_free_mark() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let reg = own_reg.cx();
    reg.set_caps(1, 1 << 20);
    let p = reg.promise().unwrap();
    let shared = reg.shared().clone();
    assert_eq!(
        shared.create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0), None),
        Err(Status::NoMemory),
        "the promised object's room is not the lock-free path's"
    );
    reg.unpromise(p);
    assert!(shared
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0), None)
        .is_ok());
}

#[test]
fn a_creation_stops_at_the_koids_end_and_changes_nothing() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let reg = own_reg.cx();
    reg.fast_forward_koid(u64::MAX - 2);
    let shared = reg.shared().clone();
    let a = shared
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0), None)
        .unwrap();
    assert_eq!(reg.koid(a), Some(u64::MAX - 2));
    let b = shared
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 2, uid: 2 }, 0), None)
        .unwrap();
    assert_eq!(reg.koid(b), Some(u64::MAX - 1));
    let (live, koid) = (reg.live(), reg.next_koid());
    assert_eq!(
        shared.create(KObj::Vmo(kcore::aspace::VmoRef { id: 3, uid: 3 }, 0), None),
        Err(Status::NoMemory),
        "the last value is never issued"
    );
    let mut t = SlotTickets::new();
    assert_eq!(reg.reserve_for(&mut t, 1), Err(Status::NoMemory));
    assert!(t.is_empty());
    assert_eq!((reg.live(), reg.next_koid()), (live, koid));
    // and the slot the refused creation took is free again, not lost: a second refusal makes no slot
    let slots = reg.slot_count();
    assert_eq!(
        shared.create(KObj::Vmo(kcore::aspace::VmoRef { id: 4, uid: 4 }, 0), None),
        Err(Status::NoMemory)
    );
    assert_eq!(reg.slot_count(), slots);
}

#[test]
fn a_slot_never_used_starts_at_the_first_generation_and_a_reused_one_keeps_its_own() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.set_first_generation(100);
    let a = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 1, uid: 1 }, 0));
    assert_eq!(a.to_words()[1], 100, "a fresh slot");
    reg.release(a);
    drop(reg.take_cleanups());
    reg.set_first_generation(500);
    let b = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 2, uid: 2 }, 0));
    assert_eq!(index(b), index(a));
    assert_eq!(b.to_words()[1], 101, "a reused slot goes on from its own");
    let c = reg
        .shared()
        .clone()
        .create(KObj::Vmo(kcore::aspace::VmoRef { id: 3, uid: 3 }, 0), None)
        .unwrap();
    assert_eq!(c.to_words()[1], 500, "a fresh slot, made lock-free");
}
