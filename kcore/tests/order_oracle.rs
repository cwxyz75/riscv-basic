//! The host's lock-order oracle (`kcore::order`, OSP4 part 2): a slot lock taken while a class after `OBJ` is held panics, as the kernel's checker does
//! in a boot. The negative controls: each of the four classes, held by a guard, by the ledger's closure or by an open section, makes a take of an
//! object panic; let go, the take passes. An address space taken under a memory lock panics too (`AS` before `VMO`, `JOBS` and `FRAME`).

mod common;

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
    for c in [
        After::As,
        After::Vmo,
        After::Jobs,
        After::Iommu,
        After::Frame,
    ] {
        let h = order::hold(c);
        assert!(take(&reg, id), "a take under {c:?} panics");
        drop(h);
        assert!(!take(&reg, id), "{c:?} let go: the take passes");
        order::section_hold(c);
        assert!(take(&reg, id), "a take under a section's {c:?} panics");
        // (a memory section's end lets its family, ledger and frames go; an address space is let go by its holder)
        order::section_end();
        order::section_clear(c);
        assert!(!take(&reg, id), "the section ended: the take passes");
    }
}

#[test]
fn an_address_space_taken_under_a_memory_lock_panics() {
    let take_as = || std::panic::catch_unwind(|| order::check_take(After::As)).is_err();
    assert!(!take_as(), "nothing held: AS may be taken");
    let a = order::hold(After::As);
    assert!(
        !take_as(),
        "a second space under the first (two at once, ascending)"
    );
    drop(a);
    for c in [After::Vmo, After::Jobs, After::Iommu, After::Frame] {
        let h = order::hold(c);
        assert!(take_as(), "AS taken under {c:?} panics");
        drop(h);
        assert!(!take_as(), "{c:?} let go: AS may be taken");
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

#[test]
fn the_ledger_taken_under_the_iommu_or_the_frames_panics() {
    let mut jobs = Jobs::new();
    let charge = |jobs: &mut Jobs| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let j: &mut dyn JobsAt = jobs;
            j.at(|_| ());
        }))
        .is_err()
    };
    assert!(!charge(&mut jobs), "nothing held: the ledger may be taken");
    for c in [After::Iommu, After::Frame] {
        let h = order::hold(c);
        assert!(charge(&mut jobs), "JOBS taken under {c:?} panics");
        drop(h);
        assert!(!charge(&mut jobs), "{c:?} let go: the ledger may be taken");
    }
}

/// The first process's object as the kernel's loader made it (OSP4 part 2, the boot's "taking Obj while holding Jobs"): a memory section that reached
/// the ledger keeps `JOBS` to its end, so an object made with a quota over that ledger is taken under it. The fix: the section ends first and the
/// charge reaches the ledger a use at a time.
#[test]
fn an_object_made_over_a_memory_sections_ledger_panics_until_the_section_ends() {
    use kcore::vmofam::MemAccess;
    let mut mm = kcore::Mm {
        db: kcore::frame::FrameDb::new(2000, 50),
        mem: common::FakeMem::default(),
    };
    let mut vmos = kcore::aspace::Vmos::new();
    let mut jobs = Jobs::new();
    let mut reg = Kobjs::new();
    let mut t = HandleTable::new(64);
    let root = kcore::job::JobId::ROOT;
    let mut mem = kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs);
    // (the loader's shape: the section charged the image's tables, then the object over `mem.jobs()`)
    mem.jobs().retain(root);
    let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        kcore::ipc::process_object_create_own_in(
            &mut reg,
            &mut t,
            false,
            &mut kcore::ipc::Quota::new(mem.jobs(), kcore::job::Payer::unpoliced(root)),
        )
    }));
    let msg = bad
        .err()
        .and_then(|e| e.downcast::<String>().ok())
        .map(|m| *m)
        .unwrap_or_default();
    assert!(
        msg.contains("slot lock") && msg.contains("Jobs"),
        "an object taken under the section's JOBS panics with the oracle's report: {msg:?}"
    );
    // (the fix: the section ends, and the charge takes the ledger around itself alone)
    mem.end();
    let made = kcore::ipc::process_object_create_own_in(
        &mut reg,
        &mut t,
        false,
        &mut kcore::ipc::Quota::new(mem.ledger(), kcore::job::Payer::unpoliced(root)),
    );
    assert!(made.is_ok(), "the section ended: the object is made");
}
