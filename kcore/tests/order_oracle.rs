//! The host's lock-order oracle (`kcore::order`, OSP4 part 2): a slot lock taken while a class after `OBJ` is held panics, as the kernel's checker does
//! in a boot. The negative controls: each of the classes, held by a guard, by a job's lock or by an open section, makes a take of an object panic;
//! let go, the take passes. An address space taken under a memory lock panics too (`AS` before `VMO`, `JOB` and `FRAME`).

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
        After::Job,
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
    for c in [After::Vmo, After::Job, After::Iommu, After::Frame] {
        let h = order::hold(c);
        assert!(take_as(), "AS taken under {c:?} panics");
        drop(h);
        assert!(!take_as(), "{c:?} let go: AS may be taken");
    }
}

/// LGS3: the ledger is no lock (its charges are atomics): a slot taken inside its closure passes. A job's own lock (`JOB`, `StdJobLocks`) is held
/// for its closure alone, and a slot taken under it panics.
#[test]
fn the_ledgers_closure_holds_no_lock() {
    let (reg, _t, id) = world();
    let mut jobs = Jobs::new();
    let l: &mut dyn JobsAt = &mut jobs;
    assert!(
        !l.at(|_| take(&reg, id)),
        "a take inside the ledger's closure passes (LGS3)"
    );
    // (a port's second lock is a slot lock too)
    let _h = order::hold(After::Job);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reg.with_q(id, |_| ()))).is_err()
    );
}

/// LGS3: a charge under the IOMMU or the frames passes (no lock); a job's lock taken under them (a creation of a job) panics, and so does a second
/// job's lock under one.
#[test]
fn a_jobs_lock_taken_under_the_iommu_or_the_frames_panics() {
    let jobs = Jobs::new();
    let job = jobs
        .create(kcore::job::JobId::ROOT, kcore::job::Limits::UNLIMITED)
        .unwrap();
    let create = |jobs: &Jobs| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let c = jobs.create(job, kcore::job::Limits::UNLIMITED).unwrap();
            jobs.release(c);
        }))
        .is_err()
    };
    assert!(!create(&jobs), "nothing held: a job's lock may be taken");
    for c in [After::Iommu, After::Frame] {
        let h = order::hold(c);
        assert!(
            jobs.charge(job, kcore::job::Resource::Objects, 1).is_ok(),
            "a charge under {c:?} takes no lock"
        );
        jobs.credit(job, kcore::job::Resource::Objects, 1);
        assert!(create(&jobs), "JOB taken under {c:?} panics");
        drop(h);
        assert!(!create(&jobs), "{c:?} let go: a job's lock may be taken");
    }
}

/// The first process's object as the kernel's loader made it (OSP4 part 2): a memory section that reached the ledger kept `JOBS` to its end until
/// LGS3, so an object made with a quota over that ledger was taken under it. Since LGS3 the ledger is no lock: the object is made over the open
/// section's ledger, and a slot taken under the section's family still panics.
#[test]
fn an_object_made_over_a_memory_sections_ledger_passes() {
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
    mem.jobs().retain(root);
    let made = kcore::ipc::process_object_create_own_in(
        &mut reg,
        &mut t,
        false,
        &mut kcore::ipc::Quota::new(mem.ledger(), kcore::job::Payer::unpoliced(root)),
    );
    assert!(made.is_ok(), "the ledger is no lock: the object is made");
    let _ = mem.fam(1);
    let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        kcore::ipc::process_object_create_own_in(
            &mut reg,
            &mut t,
            false,
            &mut kcore::ipc::Quota::new(mem.ledger(), kcore::job::Payer::unpoliced(root)),
        )
    }));
    let msg = bad
        .err()
        .and_then(|e| e.downcast::<String>().ok())
        .map(|m| *m)
        .unwrap_or_default();
    assert!(
        msg.contains("slot lock") && msg.contains("Vmo"),
        "an object taken under the section's family panics with the oracle's report: {msg:?}"
    );
    mem.end();
}
