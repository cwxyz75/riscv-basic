//! NR7 (F5): the owner of a shared PI futex is asked of the VMO's list of mappings, not of the owner's address space. Three processes map one VMO; the lock
//! passes among them with no recheck and no refusal (there is none to answer: `Lock` has no `Recheck`, and the settle limit is the caller's to make again);
//! an owner in a process that does not map the word writable (never did, or protected it read-only since) is not lent a priority: the lock answers BAD_STATE
//! and poisons the word.
mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::donate::host::HostGraph;
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::pagetable::{PageTable, Perms};
use kcore::pifutex::{Lock, Owner, PiError, PiFutexes, Unlock, Word, OWNER_DIED};
use kcore::Mm;
use std::cell::Cell;

const PAGE: u64 = 4096;
const AT: u64 = 0xffff_ffd0_0000_0000;

struct W(Cell<u64>);
impl Word for W {
    fn load(&self) -> u64 {
        self.0.get()
    }
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64> {
        if self.0.get() == old {
            self.0.set(new);
            Ok(old)
        } else {
            Err(self.0.get())
        }
    }
}

/// The process a thread belongs to: threads 11 and 12 are process 1's, 21 process 2's, 31 process 3's.
fn pid_of(t: u64) -> u64 {
    t / 10
}

struct Machine {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    spaces: Vec<AddressSpace>,
    vmo: kcore::aspace::VmoRef,
}

fn machine(perms: [Perms; 3]) -> Machine {
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let id = vmos.create(&mut jobs, 4).id;
    let vmo = vmos.vr(id);
    let mut spaces = Vec::new();
    for (i, p) in perms.iter().enumerate() {
        let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        a.set_owner_fresh(i as u64 + 1);
        // (each process maps the VMO at an address of its own, from page 0)
        a.map_region(&mut vmos, AT + (i as u64) * 16 * PAGE, 4, vmo, 0, *p)
            .unwrap();
        spaces.push(a);
    }
    Machine {
        mm,
        vmos,
        jobs,
        spaces,
        vmo,
    }
}

impl Machine {
    /// What the kernel's `live` closure answers for a shared word at `offset`: the owner's process maps it writable, in the VMO's list.
    fn live(&self, offset: u64) -> impl Fn(u64) -> Owner + '_ {
        move |t| {
            self.vmos
                .maps_writable_by(self.vmo, pid_of(t), offset)
                .into()
        }
    }
}

fn rw() -> Perms {
    Perms::RW.user()
}

/// Three processes that map the word writable pass one lock around: every lock is Acquired or Blocked and every unlock Handed or Free, whichever
/// process the owner is in (there is no third process to recheck against).
#[test]
fn an_owner_in_a_third_process_that_maps_the_word_writable_is_accepted_with_no_recheck() {
    let m = machine([rw(), rw(), rw()]);
    let (mut d, mut pi) = (HostGraph::new(), PiFutexes::new());
    for t in [11, 12, 21, 31] {
        d.add(t, 5);
    }
    let w = W(Cell::new(0));
    let key = (m.vmo.uid, 0x40);
    let live = m.live(0x40);
    let sink = &mut |_| {};
    assert_eq!(
        pi.lock(&d, &w, key, 11, &live, true, sink),
        Ok(Lock::Acquired)
    );
    // the owner (process 1) is in a process neither of the first two waiters is in, and in the same one as the third
    for t in [21, 31, 12] {
        assert_eq!(
            pi.lock(&d, &w, key, t, &live, true, sink),
            Ok(Lock::Blocked),
            "thread {t}"
        );
    }
    // the lock passes 11 -> 21 (process 2) -> 31 (process 3) -> 12 (process 1) -> free
    for (owner, next) in [(11, Some(21)), (21, Some(31)), (31, Some(12)), (12, None)] {
        match (pi.unlock(&d, &w, key, owner, sink), next) {
            (Ok(Unlock::Handed { to }), Some(n)) => assert_eq!(to, n),
            (Ok(Unlock::Free), None) => {}
            (r, n) => panic!("unlock by {owner}: {r:?}, wanted {n:?}"),
        }
    }
    assert_eq!(w.0.get(), 0);
    d.audit().unwrap();
    pi.audit(&d).unwrap();
}

/// An owner in a process that does not map the word writable (a read-only mapping, or none) is not lent a priority: BAD_STATE, the word poisoned. A
/// process that protected its mapping read-only is no owner from then on, and one that made it writable again is one again.
#[test]
fn an_owner_in_a_process_that_does_not_map_the_word_writable_is_bad_state() {
    let mut m = machine([rw(), rw(), Perms::R.user()]);
    let (mut d, mut pi) = (HostGraph::new(), PiFutexes::new());
    for t in [11, 21, 31] {
        d.add(t, 5);
    }
    let sink = &mut |_| {};
    // the word names thread 31, whose process maps it read-only
    let w = W(Cell::new(31));
    let key = (m.vmo.uid, 0x40);
    assert_eq!(
        pi.lock(&d, &w, key, 21, m.live(0x40), true, sink),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0, "the word is poisoned");
    // process 2 owns it, then protects its mapping read-only: the next locker finds no owner, and the word is poisoned
    let w = W(Cell::new(0));
    assert_eq!(
        pi.lock(&d, &w, key, 21, m.live(0x40), true, sink),
        Ok(Lock::Acquired)
    );
    let (mm, vmos, jobs) = (&mut m.mm, &mut m.vmos, &mut m.jobs);
    m.spaces[1]
        .protect_range(mm, vmos, jobs, AT + 16 * PAGE, 4 * PAGE, Perms::R.user())
        .unwrap();
    assert_eq!(
        pi.lock(&d, &w, key, 11, m.live(0x40), true, sink),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0);
    // writable again (the ceiling allows it): the answer follows the permissions
    let (mm, vmos, jobs) = (&mut m.mm, &mut m.vmos, &mut m.jobs);
    m.spaces[1]
        .protect_range(mm, vmos, jobs, AT + 16 * PAGE, 4 * PAGE, rw())
        .unwrap();
    assert!(m.live(0x40)(21) == Owner::Live);
    // a word on a page the mapping does not cover is nobody's
    assert!(m.live(4 * PAGE)(11) == Owner::Gone);
}
