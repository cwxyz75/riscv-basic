//! DSC4 (OD428, OD439): a `vmo_seal` with WRITE racing a writable mapping of the same VMO, under loom and shuttle. The kernel does each side in **one hold of the VMO's family's lock**: the
//! mapping's section asks the VMO whether it is barred from writes (`Vmos::is_write_barred`, `ksys::map_policy`) and inserts the region in that same section (`AddressSpace::map_region`, which
//! counts it in `write_maps`); the seal looks at `write_maps` and sets the seal (`Vmos::seal`) in one hold. So in every schedule exactly one of the two is refused: the map
//! (the VMO is sealed, and no writable mapping exists) or the seal (BAD_STATE, `VmoError::Mapped`, and the mapping lives). Never both succeed.
//!
//! Negative control (must FAIL under loom and shuttle): `--features fault-seal-count-before-hold`: the seal looks at the count in one hold and sets the seal in another, which is a
//! `Vmos::seal` that does not look at the count itself (the feature) preceded by a look of the test's own, in a hold of its own.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test seal_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test seal_concurrency --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

const BASE: u64 = 0xffff_ffd0_0000_0000;

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// The family's memory, behind the one lock the kernel's section holds.
struct World {
    vmos: Vmos,
    space: AddressSpace,
    vmo: VmoRef,
}

fn world() -> World {
    let mut mm = Mm {
        db: FrameDb::new(200, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let vmo = vmos
        .create_in(&mut jobs, 2, job, vmos.host_uids(1))
        .unwrap();
    let space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    World { vmos, space, vmo }
}

#[test]
fn a_write_seal_and_a_writable_mapping_are_never_both_made() {
    explore(|| {
        let w = Arc::new(Mutex::new(world()));
        let (wm, ws) = (w.clone(), w.clone());
        // the mapping: one section, as `process_map`'s
        let mapper = thread::spawn(move || {
            let mut g = wm.lock().unwrap();
            let w = &mut *g;
            if w.vmos.is_write_barred(w.vmo.id) {
                return false;
            }
            w.space
                .map_region(&mut w.vmos, BASE, 2, w.vmo, 0, Perms::RW)
                .unwrap();
            true
        });
        let sealer = thread::spawn(move || {
            if cfg!(feature = "fault-seal-count-before-hold") {
                // the count looked at in one hold, the seal set in another
                let busy = {
                    let g = ws.lock().unwrap();
                    g.vmos.is_write_mapped(g.vmo.id)
                };
                if busy {
                    return Err(VmoError::Mapped);
                }
            }
            let mut g = ws.lock().unwrap();
            let id = g.vmo.id;
            g.vmos.seal(id, abi::vmo_seals::WRITE)
        });
        let mapped = mapper.join().unwrap();
        let sealed = sealer.join().unwrap();
        let g = w.lock().unwrap();
        assert_eq!(
            g.vmos.is_write_sealed(g.vmo.id),
            sealed.is_ok(),
            "the seal is what the call said"
        );
        assert_eq!(g.vmos.is_write_mapped(g.vmo.id), mapped);
        assert!(
            !(mapped && sealed.is_ok()),
            "a VMO sealed against writes has a writable mapping"
        );
        assert!(
            mapped || sealed.is_ok(),
            "both were refused: the seal refused for a mapping that was never made"
        );
        if let Err(e) = sealed {
            assert_eq!(e, VmoError::Mapped);
        }
    });
}
