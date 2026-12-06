//! The host's lock-order oracle (`kcore::order`, OSP4 part 2): a slot lock taken while a class after `OBJ` is held panics, as the kernel's checker does
//! in a boot. The negative controls: each of the four classes, held by a guard, by the ledger's closure or by an open section, makes a take of an
//! object panic; let go, the take passes.

use kcore::handle::HandleTable;
use kcore::ipc::{event_create, Kobjs};
use kcore::job::{Jobs, JobsAt};
use kcore::order::{self, After};

fn world() -> (Kobjs, HandleTable, kcore::object::ObjId) {
    let mut reg = Kobjs::new();
    let mut t = HandleTable::new(64);
    let h = event_create(&mut reg, &mut t).unwrap();
    let id = t.get(h).unwrap().obj;
    (reg, t, id)
}

fn take(reg: &Kobjs, id: kcore::object::ObjId) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reg.with_obj(id, |_| ()))).is_err()
}

#[test]
fn a_slot_taken_under_each_later_class_panics() {
    let (reg, _t, id) = world();
    assert!(!take(&reg, id), "no class held: the take passes");
    for c in [After::As, After::Vmo, After::Jobs, After::Frame] {
        let h = order::hold(c);
        assert!(take(&reg, id), "a take under {c:?} panics");
        drop(h);
        assert!(!take(&reg, id), "{c:?} let go: the take passes");
        order::section_hold(c);
        assert!(take(&reg, id), "a take under a section's {c:?} panics");
        order::section_end();
        assert!(!take(&reg, id), "the section ended: the take passes");
    }
}

#[test]
fn the_ledgers_closure_holds_jobs() {
    let (reg, _t, id) = world();
    let mut jobs = Jobs::new();
    let l: &mut dyn JobsAt = &mut jobs;
    assert!(
        l.at(|_| take(&reg, id)),
        "a take inside the ledger's closure panics"
    );
    assert!(!take(&reg, id), "after it, the take passes");
    // (a port's second lock is a slot lock too)
    let _h = order::hold(After::Jobs);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reg.with_q(id, |_| ()))).is_err()
    );
}
