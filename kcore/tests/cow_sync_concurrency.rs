//! T335 section 4, check 3, and the AS2 control (slice E, ASC4, OD285): the copy-on-write sync by the thread that logged it, under the model checkers.
//!
//! **Shuttle, the kernel's own code** (`kcore::aspace`, `kcore::mapwalk`): one VMO family behind its lock (`VMO`: the store, the ledger and the
//! frames, as one section takes them) and three address spaces, each behind its own lock (`AS`), taken before the family's as the kernel does
//! (AS1). A root VMO with nothing committed, mapped writable in spaces 1 and 2, and a PRIVATE child of it mapped in space 3, which has read its
//! pages (translations of the shared zero frame). Three model threads (harts):
//!
//! * two **loggers** (threads 1 and 2): each write-faults a page of the root in its own space (a first touch in a VMO with a child: the page becomes
//!   visible to the child, and the fault logs it under the thread's id), then syncs **its own entries**: `copy_sync_begin` under the family's lock,
//!   and each visit of the walk holding the owner's `AS` alone and then the family's, clearing that space's translations of that node; then it
//!   reports done;
//! * a **third space's thread**: a read fault in space 3 and an unmap of a page there, each under space 3's `AS` and the family's.
//!
//! Property (checked by an oracle that takes every lock, as the system never does, when a logger reports done): **no translation of the page that
//! logger logged shows the zero frame where the family now gives that node a page.** Negative control: one log taken by whichever thread comes first
//! (`Sync::Shared`: a logger takes every thread's entries, and no big lock serialises the syncs): the checker finds a logger done while the other is
//! mid-walk with its entry.
//!
//! **Loom, the protocol** in miniature (the same three threads over a family's log of `(thread, page)` entries and versioned pages, and spaces whose
//! translations show a version), with the same property and negative control; and **the AS2 control** (T335 "The AS2 control", T214 (3)): a space's
//! region map and page table under its `AS` lock, a walk of family A (clear and write-protect its region's entries, under `AS` then A's lock) and a
//! fault on family B (read B's region and install an entry, under `AS` then B's lock). With `AS` the checker passes; with the fault skipping `AS`
//! (`fault-skip-as-lock`, model side: a parameter of the test, a standing negative control) the two families' locks do not separate them and loom
//! reports the torn access of the space's state.
//!
//! Run by `make os-models` with `RUSTFLAGS="--cfg loom"` and `--cfg shuttle`; without either cfg this file is empty.
#![cfg(any(loom, shuttle))]

#[cfg(shuttle)]
mod common;

#[cfg(shuttle)]
mod real {
    use super::common::FakeMem;
    use kcore::aspace::{Access, AddressSpace, ChildMode, VmoRef, Vmos};
    use kcore::frame::FrameDb;
    use kcore::job::{JobId, Jobs, Limits};
    use kcore::pagetable::{PageTable, Perms};
    use kcore::Mm;
    use shuttle::sync::{Arc, Mutex};
    use shuttle::thread;

    const PAGE: u64 = 4096;
    const PAGES: u64 = 4;
    const BASE: u64 = 0x10_0000_0000;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Sync {
        /// Each logger takes its own entries.
        Own,
        /// Negative control: one log, taken by whichever logger comes first.
        Shared,
    }

    /// The family's lock: its store, and the ledger and frames a section takes after it.
    struct Fam {
        mm: Mm<FakeMem>,
        vmos: Vmos,
        jobs: Jobs,
        root: VmoRef,
        child: VmoRef,
    }

    struct World {
        fam: Mutex<Fam>,
        /// Spaces 1, 2 and 3 (owners 1, 2, 3), each under its `AS` lock.
        spaces: Vec<Mutex<AddressSpace>>,
    }

    fn world() -> World {
        let mut mm = Mm {
            db: FrameDb::new(4000, 400),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_n(2).unwrap();
        let root = vmos
            .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
            .unwrap();
        let child = vmos
            .child_prepare(
                &mut jobs,
                root.id,
                0,
                PAGES,
                job,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, child.id, root.id, 0, PAGES, ChildMode::Private);
        let mut spaces = Vec::new();
        for owner in 1..=3u64 {
            let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
            a.set_owner_fresh(owner);
            let (vmo, perms) = if owner == 3 {
                (child, Perms::R)
            } else {
                (root, Perms::RW)
            };
            a.map_region(&mut vmos, BASE, PAGES, vmo, 0, perms).unwrap();
            if owner == 3 {
                for p in 0..PAGES {
                    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + p * PAGE, Access::Read)
                        .unwrap();
                }
            }
            spaces.push(Mutex::new(a));
        }
        World {
            fam: Mutex::new(Fam {
                mm,
                vmos,
                jobs,
                root,
                child,
            }),
            spaces,
        }
    }

    /// Logger `t` (in space `t`) writes page `page` of the root, then syncs its own entries (or, `Shared`, every entry it finds), then reports done.
    fn logger(w: &World, t: u64, page: u64, sync: Sync) {
        {
            let mut a = w.spaces[(t - 1) as usize].lock().unwrap();
            let mut f = w.fam.lock().unwrap();
            let Fam { mm, vmos, jobs, .. } = &mut *f;
            vmos.set_logger(t);
            a.handle_fault(mm, vmos, jobs, BASE + page * PAGE, Access::Write)
                .unwrap();
        }
        let mut taken = Vec::new();
        loop {
            // (the family's lock alone: the entry, and the walk begun in the same hold)
            let walk = {
                let mut f = w.fam.lock().unwrap();
                match sync {
                    Sync::Own => f.vmos.copy_sync_begin(t),
                    Sync::Shared => {
                        if taken.is_empty() {
                            for u in [1, 2] {
                                while let Some(e) = f.vmos.take_copy_of(u) {
                                    taken.push(e);
                                }
                            }
                        }
                        taken.pop().map(|(n, first, c)| {
                            kcore::mapwalk::MapperWalk::new(&f.vmos, n, first, c)
                        })
                    }
                }
            };
            let Some(mut walk) = walk else { break };
            loop {
                let v = {
                    let f = w.fam.lock().unwrap();
                    walk.next_visit(&f.vmos)
                };
                let Some(v) = v else { break };
                // (one space at a time: its `AS`, then the family's)
                let mut a = w.spaces[(v.owner - 1) as usize].lock().unwrap();
                let mut f = w.fam.lock().unwrap();
                let (first, count) = v.span();
                a.unmap_vmo_pages(&mut f.mm, v.node, first, count);
            }
            if sync == Sync::Own {
                let f = &mut *w.fam.lock().unwrap();
                while f.vmos.copy_sync_end(&mut f.mm) {}
            }
        }
        check(w, page);
    }

    /// The oracle, when a logger reports done: every lock, in order; no space translates the logged page of the child to the zero frame now that the
    /// root has a page there.
    fn check(w: &World, page: u64) {
        let spaces: Vec<_> = w.spaces.iter().map(|s| s.lock().unwrap()).collect();
        let f = w.fam.lock().unwrap();
        let zero = f.vmos.zero_pfn();
        if f.vmos.frame(f.child.id, page) == zero {
            return;
        }
        let shown = spaces[2]
            .table()
            .translate(&f.mm, BASE + page * PAGE)
            .map(|t| t.pfn);
        assert!(
            shown.is_none() || shown != zero,
            "a logger reported done while space 3 still shows the zero frame at the child's page {page} (root {:#x})",
            f.root.id
        );
    }

    /// The third space's thread: a read fault and an unmap in space 3.
    fn third(w: &World) {
        {
            let mut a = w.spaces[2].lock().unwrap();
            let mut f = w.fam.lock().unwrap();
            let Fam { mm, vmos, jobs, .. } = &mut *f;
            vmos.set_logger(3);
            let _ = a.handle_fault(mm, vmos, jobs, BASE + 2 * PAGE, Access::Read);
        }
        {
            let mut a = w.spaces[2].lock().unwrap();
            let mut f = w.fam.lock().unwrap();
            let Fam { mm, vmos, jobs, .. } = &mut *f;
            a.unmap_range(mm, vmos, jobs, BASE + 3 * PAGE, PAGE)
                .unwrap();
        }
    }

    pub fn run(sync: Sync) {
        let w = Arc::new(world());
        let hs: Vec<_> = [1u64, 2]
            .into_iter()
            .map(|t| {
                let w = w.clone();
                thread::spawn(move || logger(&w, t, t - 1, sync))
            })
            .chain(std::iter::once({
                let w = w.clone();
                thread::spawn(move || third(&w))
            }))
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    }
}

#[cfg(shuttle)]
#[test]
fn a_logger_that_reports_done_leaves_no_stale_translation_of_its_pages() {
    shuttle::check_random(|| real::run(real::Sync::Own), 1000);
}

#[cfg(shuttle)]
#[test]
fn negative_control_one_shared_log_taken_by_whichever_logger_comes_first_is_caught() {
    let caught = std::panic::catch_unwind(|| {
        shuttle::check_random(|| real::run(real::Sync::Shared), 1000);
    });
    assert!(
        caught.is_err(),
        "a logger done while another was mid-walk with its entry went unnoticed"
    );
}

#[cfg(loom)]
mod proto {
    use loom::sync::{Arc, Mutex};
    use loom::thread;

    /// The family's lock: the log of `(thread, page)` entries, and each page's version (a copy makes a new one).
    struct Fam {
        log: Vec<(u64, usize)>,
        version: [u32; 2],
    }

    /// Spaces 1 and 2 (the loggers') and 3, each translating pages 0 and 1 to the version it showed when the translation was made.
    struct World {
        fam: Mutex<Fam>,
        spaces: [Mutex<[Option<u32>; 2]>; 3],
    }

    pub fn run(shared: bool) {
        let w = Arc::new(World {
            fam: Mutex::new(Fam {
                log: Vec::new(),
                version: [0; 2],
            }),
            spaces: [
                Mutex::new([None; 2]),
                Mutex::new([None; 2]),
                Mutex::new([Some(0), Some(0)]),
            ],
        });
        let mut hs = Vec::new();
        for t in [1u64, 2] {
            let w = w.clone();
            hs.push(thread::spawn(move || {
                let page = (t - 1) as usize;
                {
                    // the copy, logged under the thread's id
                    let _a = w.spaces[page].lock().unwrap();
                    let mut f = w.fam.lock().unwrap();
                    f.version[page] += 1;
                    f.log.push((t, page));
                }
                // the sync: its own entries (or every entry, the negative control), then each space one at a time
                let mine: Vec<usize> = {
                    let mut f = w.fam.lock().unwrap();
                    let (take, keep): (Vec<_>, Vec<_>) =
                        f.log.iter().partition(|e| shared || e.0 == t);
                    f.log = keep;
                    take.into_iter().map(|e| e.1).collect()
                };
                for p in mine {
                    for s in &w.spaces {
                        let mut tr = s.lock().unwrap();
                        let f = w.fam.lock().unwrap();
                        if tr[p].is_some_and(|v| v < f.version[p]) {
                            tr[p] = None;
                        }
                    }
                }
                // done: the oracle
                let trs: Vec<_> = w.spaces.iter().map(|s| *s.lock().unwrap()).collect();
                let f = w.fam.lock().unwrap();
                for tr in trs {
                    assert!(
                        tr[page].is_none_or(|v| v == f.version[page]),
                        "thread {t} done while a space shows an older version of its page"
                    );
                }
            }));
        }
        {
            let w = w.clone();
            hs.push(thread::spawn(move || {
                // a fault (a read maps the version the family has) and an unmap, in space 3
                {
                    let mut tr = w.spaces[2].lock().unwrap();
                    let f = w.fam.lock().unwrap();
                    tr[1] = Some(f.version[1]);
                }
                w.spaces[2].lock().unwrap()[0] = None;
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
    }

    /// The AS2 control: a space's state (two regions, one per family, and their page-table entries) under its `AS` lock; a walk of family A and a
    /// fault on family B. `skip_as`: the fault takes B's lock alone.
    pub fn as2(skip_as: bool) {
        use loom::cell::UnsafeCell;
        struct Space {
            /// Region `i` belongs to family `i`: (first page, pages, writable); entries per page (0: none).
            regions: [(usize, usize, bool); 2],
            pt: [u32; 4],
        }
        struct W {
            as_lock: Mutex<()>,
            space: UnsafeCell<Space>,
            fams: [Mutex<u32>; 2],
        }
        // SAFETY (model): every access to `space` is under `as_lock`, except the fault's when `skip_as` (the control loom must catch).
        unsafe impl Sync for W {}
        let w = Arc::new(W {
            as_lock: Mutex::new(()),
            space: UnsafeCell::new(Space {
                regions: [(0, 2, true), (2, 2, true)],
                pt: [7, 7, 0, 0],
            }),
            fams: [Mutex::new(7), Mutex::new(9)],
        });
        let walker = {
            let w = w.clone();
            thread::spawn(move || {
                let _as = w.as_lock.lock().unwrap();
                let _a = w.fams[0].lock().unwrap();
                // clear family A's entries and write-protect its region
                w.space.with_mut(|s| {
                    let s = unsafe { &mut *s };
                    let (first, n, _) = s.regions[0];
                    for e in &mut s.pt[first..first + n] {
                        *e = 0;
                    }
                    s.regions[0].2 = false;
                });
            })
        };
        let fault = {
            let w = w.clone();
            thread::spawn(move || {
                let _as = (!skip_as).then(|| w.as_lock.lock().unwrap());
                let b = w.fams[1].lock().unwrap();
                // read family B's region and install its first page
                w.space.with_mut(|s| {
                    let s = unsafe { &mut *s };
                    let (first, _, _) = s.regions[1];
                    s.pt[first] = *b;
                });
            })
        };
        walker.join().unwrap();
        fault.join().unwrap();
        w.space.with(|s| {
            let s = unsafe { &*s };
            assert_eq!((s.pt, s.regions[0].2), ([0, 0, 9, 0], false));
        });
    }
}

#[cfg(loom)]
fn bounded() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

#[cfg(loom)]
#[test]
fn a_logger_that_reports_done_leaves_no_older_version_of_its_page() {
    bounded().check(|| proto::run(false));
}

#[cfg(loom)]
#[test]
fn negative_control_one_shared_log_without_a_big_lock_is_caught() {
    let caught = std::panic::catch_unwind(|| bounded().check(|| proto::run(true)));
    assert!(
        caught.is_err(),
        "a logger done while another was mid-walk with its entry went unnoticed"
    );
}

#[cfg(loom)]
#[test]
fn as2_a_fault_and_a_walk_on_two_families_are_kept_apart_by_the_spaces_lock() {
    bounded().check(|| proto::as2(false));
}

#[cfg(loom)]
#[test]
fn negative_control_as2_a_fault_that_skips_the_spaces_lock_is_caught() {
    let caught = std::panic::catch_unwind(|| bounded().check(|| proto::as2(true)));
    assert!(
        caught.is_err(),
        "a fault without AS beside a walk on another family went unnoticed"
    );
}
