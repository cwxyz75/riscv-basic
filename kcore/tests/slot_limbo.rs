//! OSP3, OD319: an object slot that is freed is **not handed out again** until the kernel's epoch domain says no lock-free reader that began before the
//! free can still hold the object (`Registry::set_deferred_reuse`, `limbo_take`, `reuse_slot`). A stale id of the freed object fails at once whatever
//! happens to the slot (its generation moved on when the object went).
use kcore::ipc::{KObj, Kobjs};

#[test]
fn a_freed_slot_waits_in_limbo_and_is_reused_only_after_it_is_given_back() {
    let mut reg = Kobjs::new();
    reg.set_deferred_reuse(true);
    let a = reg.create(KObj::Vmo(1));
    reg.release(a);
    assert!(!reg.is_alive(a), "the object is gone at once");
    assert_eq!(reg.limbo_len(), 1, "its slot waits");
    // (new objects take new slots while it waits)
    let b = reg.create(KObj::Vmo(2));
    assert_ne!(
        a.to_words()[0],
        b.to_words()[0],
        "the slot was handed out while in limbo"
    );
    // the kernel retires it through its epoch, and gets it back later
    let slot = reg.limbo_take().expect("the freed slot");
    assert_eq!(slot as u64, a.to_words()[0]);
    assert_eq!(reg.limbo_len(), 0);
    // (a bag with no room puts it back, and nothing is lost)
    reg.limbo_untake(slot);
    assert_eq!(reg.limbo_len(), 1);
    let slot = reg.limbo_take().unwrap();
    reg.reuse_slot(slot);
    let c = reg.create(KObj::Vmo(3));
    assert_eq!(
        c.to_words()[0],
        a.to_words()[0],
        "the slot is reused after it is given back"
    );
    assert_ne!(c, a, "with a newer generation");
    assert!(
        !reg.is_alive(a),
        "the stale id of the old object stays dead"
    );
    assert!(reg.is_alive(c) && reg.is_alive(b));
}

#[test]
fn without_deferral_a_freed_slot_is_reused_at_once() {
    let mut reg = Kobjs::new();
    let a = reg.create(KObj::Vmo(1));
    reg.release(a);
    assert_eq!(reg.limbo_len(), 0);
    let b = reg.create(KObj::Vmo(2));
    assert_eq!(a.to_words()[0], b.to_words()[0]);
    assert!(!reg.is_alive(a));
}

#[test]
fn a_sweep_that_frees_an_object_sends_its_slot_to_limbo_too() {
    let mut reg = Kobjs::new();
    reg.set_deferred_reuse(true);
    let a = reg.create(KObj::Vmo(1));
    // (no handle holds it: the sweep finds it unreachable)
    assert_eq!(reg.sweep(&[]), 1);
    assert!(!reg.is_alive(a));
    assert_eq!(reg.limbo_len(), 1);
}

#[test]
fn slots_out_in_the_epoch_bag_keep_their_room_reserved() {
    // (OSP3 review: a slot taken out of limbo is not live, free or in limbo, yet it comes back to `free` and new slots are made meanwhile)
    let mut reg = Kobjs::new();
    reg.set_deferred_reuse(true);
    let mut out = alloc_vec();
    for round in 0..300u64 {
        reg.reserve_for(1).unwrap();
        let id = reg.create(KObj::Vmo(round));
        reg.release(id);
        out.push(reg.limbo_take().expect("the freed slot"));
    }
    reg.reserve_for(1).unwrap();
    for s in out {
        reg.reuse_slot(s);
    }
    reg.reserve_for(1).unwrap();
    let id = reg.create(KObj::Vmo(1));
    assert!(reg.is_alive(id));
}

fn alloc_vec() -> Vec<u32> {
    Vec::new()
}
