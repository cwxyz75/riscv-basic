//! T321 (PG1, PG2, TLB2, J6): the reclaim sweep of a pager's VMO against a reference. Random supplies, kernel reads, faults (loads and stores), `vmo_write`s,
//! writeback begins and dones and sweep steps are run over the real store and over a page-by-page reference, and after every step:
//!
//! * the sweep's step is the reference's (the pages aged, the run of victims, where the next step goes on: a clock over the clean pages, a page used since the
//!   sweep last passed it gets its second chance);
//! * **a dirty or in-transit page is never dropped**, and no page is dropped that a mapping or a read used since the sweep passed it (the accessed flag the
//!   aging pass took away is set again by the fault the next access takes, `Lookup::Aged`);
//! * a dropped page's next read, load or store asks the pager, and a supply brings it back;
//! * the pager VMO's job is charged for exactly the pages present, and the frames balance (J6: no frame is held that no page, no table and no source holds).
//!
//! The negative control is the first assertion's mutation (a sweep that names dirty pages as victims): `cargo mutants` or a hand edit of `PageMap::reclaim_scan`
//! (the `clean` mask without `!(dirty | transit)`) must fail this file.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{Access, AddressSpace, FaultError, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagemap::PageState;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0xffff_ffd0_0000_0000;
const N: u64 = 150;

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Absent,
    Clean,
    Dirty,
    Transit,
}

/// What the reference finds in one step: the pages aged, the run of victims and where the hand goes.
type RefPick = (Vec<u64>, Option<(u64, u64)>, u64);

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    a: AddressSpace,
    pv: u64,
    src: u64,
    mine: JobId,
    // the reference
    st: [St; N as usize],
    recent: [bool; N as usize],
    hand: u64,
    /// The frames the machine began with, counting what the world holds from the start back in (`check`).
    frames0: i64,
}

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mine = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            mine,
            (7, None),
            0x77,
            (N * 4096, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    a.map_region(&mut vmos, BASE, N, pv, 0, Perms::RW).unwrap();
    let src = vmos.create(&mut jobs, N).id;
    let frames0 = mm.db.free_count() as i64 + a.table().table_frames(&mm.mem, false) as i64;
    W {
        mm,
        vmos,
        jobs,
        a,
        pv: pv.id,
        src,
        mine,
        st: [St::Absent; N as usize],
        recent: [false; N as usize],
        hand: 0,
        frames0,
    }
}

impl W {
    fn supply(&mut self, p: u64) {
        self.vmos
            .write(
                &mut self.mm,
                &mut self.jobs,
                self.src,
                p * 4096,
                &[p as u8; 4096],
            )
            .unwrap();
        assert_eq!(
            self.vmos
                .supply(&mut self.mm, &mut self.jobs, self.pv, p, 1, self.src, p),
            Ok(1)
        );
        self.st[p as usize] = St::Clean;
        self.recent[p as usize] = true;
    }

    /// The accessed flags of the mapped pages (what a sweep's aging will find), by page.
    fn accessed(&self) -> Vec<Option<bool>> {
        (0..N)
            .map(|p| {
                self.a
                    .table()
                    .translate(&self.mm, BASE + p * 4096)
                    .map(|t| t.accessed)
            })
            .collect()
    }

    /// The reference's step (`PageMap::reclaim_scan` page by page): (aged pages, run, next).
    fn expected_pick(&self, from: u64) -> Option<RefPick> {
        let clean = |p: u64| p < N && self.st[p as usize] == St::Clean;
        // the first clean page at or after `from`
        let q = (from..N).find(|&p| clean(p))?;
        let key = q / 64;
        let start = if key == from / 64 { from } else { key * 64 };
        let (mut aged, mut run) = (Vec::new(), None::<(u64, u64)>);
        let mut stop = (key + 1) * 64;
        for p in start..(key + 1) * 64 {
            if !clean(p) {
                if run.is_some() {
                    stop = p;
                    break;
                }
                continue;
            }
            if self.recent[p as usize] {
                if run.is_some() {
                    stop = p;
                    break;
                }
                aged.push(p);
            } else {
                run = Some(match run {
                    Some((a, _)) => (a, p + 1),
                    None => (p, p + 1),
                });
            }
        }
        Some((aged, run, stop))
    }

    /// One step of the sweep, driven as the kernel drives it (`ksys::reclaim`): pick, age (and test the victims), keep what was used, drop the run.
    /// Returns the pages dropped.
    fn sweep(&mut self, tag: &str) -> Vec<u64> {
        let before = self.accessed();
        // (the reference first: from the hand, then from the start, as the store does when it comes round)
        let want = self
            .expected_pick(self.hand)
            .or_else(|| self.expected_pick(0));
        let pick = self.vmos.reclaim_scan(&mut |_| false);
        let Some((aged, run, next)) = want else {
            assert!(
                pick.is_none(),
                "{tag}: the sweep found a page the reference has not"
            );
            assert!(
                !self.vmos.has_reclaim(),
                "{tag}: nothing is due when no clean page is left"
            );
            self.hand = 0;
            return vec![];
        };
        let pick =
            pick.unwrap_or_else(|| panic!("{tag}: the reference has a step, the store none"));
        assert_eq!(pick.vmo, self.vmos.vr(self.pv), "{tag}");
        let got_aged: Vec<u64> = (0..64)
            .filter(|b| pick.aged >> b & 1 != 0)
            .map(|b| pick.base + b)
            .collect();
        assert_eq!(got_aged, aged, "{tag}: the pages aged");
        assert_eq!(pick.run, run, "{tag}: the run of victims");
        // the reference's hand follows the step
        self.hand = next;
        for &p in &aged {
            self.recent[p as usize] = false;
        }
        let victims = pick.victims();
        // age: the accessed flags of the mapped pages of the step are taken away, and the ones that were set are reported
        let mask = pick.aged | victims;
        let used = self
            .a
            .age_vmo_pages(&mut self.mm, pick.vmo, pick.base, mask);
        let batch = self.a.take_batch();
        for b in 0..64u64 {
            let p = pick.base + b;
            let was = if p < N { before[p as usize] } else { None };
            let want_used = mask >> b & 1 != 0 && was == Some(true);
            assert_eq!(used >> b & 1 != 0, want_used, "{tag}: used, page {p}");
            if p < N && mask >> b & 1 != 0 && was.is_some() {
                let now = self.a.table().translate(&self.mm, BASE + p * 4096).unwrap();
                assert!(!now.accessed, "{tag}: the flag of page {p} is clear");
            }
        }
        assert_eq!(
            batch.is_empty(),
            used == 0,
            "{tag}: aging with a change is a downgrade for the shootdown, with none it is nothing"
        );
        self.vmos.reclaim_keep(pick.vmo.id, pick.base, used);
        for b in 0..64u64 {
            if used >> b & 1 != 0 {
                self.recent[(pick.base + b) as usize] = true;
            }
        }
        let Some((lo, hi)) = pick.run else {
            return vec![];
        };
        if used & victims != 0 {
            return vec![];
        }
        // drop: the pages leave the index, then every mapping of them goes, then the frames (the host has no harts to shoot down)
        assert_eq!(
            self.vmos.range_begin(&mut self.jobs, self.pv, lo, hi, None),
            Ok(true),
            "{tag}"
        );
        let mut dropped = vec![];
        loop {
            let mut out = [0u64; 64];
            let st = self
                .vmos
                .range_step(&mut self.jobs, self.pv, &mut out, &|_, _| false)
                .unwrap();
            let vr_pv = self.vmos.vr(self.pv);
            self.a
                .unmap_vmo_pages(&mut self.mm, vr_pv, st.lo, st.next - st.lo);
            let _ = self.a.take_batch();
            self.vmos.range_free(&mut self.mm, &out[..st.n]);
            dropped.extend(st.lo..st.next);
            if st.done {
                break;
            }
        }
        self.vmos
            .range_end(&mut self.mm, &mut self.jobs, self.pv, true);
        // (the decommit's steps take the clean pages of the range and leave the rest: here the range holds only victims)
        dropped.retain(|&p| self.st[p as usize] == St::Clean);
        for &p in &dropped {
            self.st[p as usize] = St::Absent;
            self.recent[p as usize] = false;
        }
        dropped
    }

    fn check(&mut self, tag: &str) {
        for p in 0..N {
            let got = match self.vmos.page_state(self.pv, p) {
                None => St::Absent,
                Some(PageState::Clean) => St::Clean,
                Some(PageState::Dirty) => St::Dirty,
                Some(PageState::Transit) => St::Transit,
            };
            assert_eq!(got, self.st[p as usize], "{tag}: page {p}");
            // PG2: a writable translation only of a dirty page
            if self
                .a
                .table()
                .translate(&self.mm, BASE + p * 4096)
                .is_some_and(|t| t.perms.write)
            {
                assert_eq!(got, St::Dirty, "{tag}: PG2, page {p}");
            }
            // a mapped page is a present page (a dropped page has no translation left: TLB2's table half)
            if self
                .a
                .table()
                .translate(&self.mm, BASE + p * 4096)
                .is_some()
            {
                assert_ne!(
                    got,
                    St::Absent,
                    "{tag}: a translation of a dropped page, page {p}"
                );
            }
        }
        let present = self.st.iter().filter(|s| **s != St::Absent).count() as u64;
        assert_eq!(
            self.jobs.usage(self.mine).unwrap().get(Resource::Pages),
            present,
            "{tag}: J6, the pager VMO's job is charged for the pages present"
        );
        // frames: the pages present, the tables the faults built, and the source's committed pages (it keeps what it was not asked to give)
        let tables = self.a.table().table_frames(&self.mm.mem, false) as i64;
        let src = self.vmos.committed_pages(self.src).unwrap() as i64;
        let used = self.frames0 - self.mm.db.free_count() as i64;
        assert_eq!(
            used,
            present as i64 + tables + src,
            "{tag}: J6, the frames balance"
        );
    }
}

#[test]
fn the_sweep_follows_a_reference_clock_and_never_drops_what_it_must_not() {
    for seed in 1..=30u64 {
        let mut w = world();
        let mut rng = Rng::new(seed);
        let mut buf = [0u8; 4];
        let mut dropped_total = 0usize;
        for step in 0..500 {
            let p = rng.below(N);
            let op = rng.below(12);
            let tag = format!("seed {seed} step {step} op {op} page {p}");
            match op {
                0 | 1 => {
                    if w.st[p as usize] == St::Absent {
                        w.supply(p);
                    }
                }
                2 => {
                    // a kernel read: a present page is read (and used); an absent one asks the pager
                    let r = w.vmos.read(&mut w.mm, w.pv, p * 4096, &mut buf);
                    if w.st[p as usize] == St::Absent {
                        assert_eq!(
                            r,
                            Err(VmoError::NeedPager),
                            "{tag}: a dropped page's read asks the pager"
                        );
                        let _ = w.vmos.take_need();
                    } else {
                        r.unwrap();
                        assert_eq!(buf, [p as u8; 4], "{tag}: the contents survive");
                        w.recent[p as usize] = true;
                    }
                }
                3 | 4 => {
                    // a load through the mapping (a page whose flag the aging took faults once and is used again)
                    let va = BASE + p * 4096;
                    // (a translation with the flag set lets the load through with nothing told: only a fault reaches the kernel, and the sweep sees such a
                    // use by the flag)
                    let hit = w.a.table().translate(&w.mm, va).is_some_and(|t| t.accessed);
                    let r =
                        w.a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, va, Access::Read);
                    if w.st[p as usize] == St::Absent {
                        assert!(matches!(r, Err(FaultError::NeedPager(_))), "{tag}");
                        let _ = w.vmos.take_need();
                    } else {
                        r.unwrap();
                        if !hit {
                            w.recent[p as usize] = true;
                        }
                        let t = w.a.table().translate(&w.mm, va).unwrap();
                        assert!(t.accessed, "{tag}: a used page's flag is set");
                    }
                    let _ = w.a.take_batch();
                }
                5 => {
                    // a store
                    let va = BASE + p * 4096;
                    let through =
                        w.a.table()
                            .translate(&w.mm, va)
                            .is_some_and(|t| t.perms.write);
                    if !through {
                        // (STR22: a pager's VMO is a file with the dirty trap: the server grants the page, and the store spends the grant)
                        w.vmos.trap_grant(&mut w.jobs, w.pv, 7, (p, p + 1)).unwrap();
                        let r = w.a.handle_fault(
                            &mut w.mm,
                            &mut w.vmos,
                            &mut w.jobs,
                            va,
                            Access::Write,
                        );
                        if w.st[p as usize] == St::Absent {
                            assert!(r.is_err(), "{tag}");
                            let _ = w.vmos.take_need();
                        } else {
                            r.unwrap();
                            w.st[p as usize] = St::Dirty;
                            w.recent[p as usize] = true;
                        }
                        let _ = w.a.take_batch();
                    }
                }
                6 => {
                    let r = w
                        .vmos
                        .write(&mut w.mm, &mut w.jobs, w.pv, p * 4096 + 1, &[9]);
                    if w.st[p as usize] == St::Absent {
                        assert_eq!(r, Err(VmoError::NeedPager), "{tag}");
                        let _ = w.vmos.take_need();
                    } else {
                        r.unwrap();
                        w.st[p as usize] = St::Dirty;
                        w.recent[p as usize] = true;
                    }
                }
                7 => {
                    let (lo, len) = (p, 1 + rng.below(N - p));
                    let moved = (lo..lo + len)
                        .filter(|&i| w.st[i as usize] == St::Dirty)
                        .count();
                    assert_eq!(
                        w.vmos.writeback_begin(w.pv, lo, len),
                        Ok(moved as u64),
                        "{tag}"
                    );
                    let vr_pv = w.vmos.vr(w.pv);
                    w.a.write_protect_vmo_range(&mut w.mm, vr_pv, lo, len);
                    let _ = w.a.take_batch();
                    for i in lo..lo + len {
                        if w.st[i as usize] == St::Dirty {
                            w.st[i as usize] = St::Transit;
                        }
                    }
                }
                8 => {
                    let (lo, len) = (p, 1 + rng.below(N - p));
                    let done = (lo..lo + len)
                        .filter(|&i| w.st[i as usize] == St::Transit)
                        .count();
                    assert_eq!(
                        w.vmos.writeback_done(&mut w.jobs, w.pv, lo, len),
                        Ok(done as u64),
                        "{tag}"
                    );
                    for i in lo..lo + len {
                        if w.st[i as usize] == St::Transit {
                            w.st[i as usize] = St::Clean;
                            w.recent[i as usize] = true;
                        }
                    }
                }
                _ => {
                    for _ in 0..1 + rng.below(3) {
                        let gone = w.sweep(&tag);
                        dropped_total += gone.len();
                    }
                }
            }
            w.check(&tag);
        }
        // the sweep makes progress: with nothing used in between, every clean page goes in two rounds, and the unclean ones stay
        let clean = w.st.iter().filter(|s| **s == St::Clean).count();
        for _ in 0..(2 * N / 8 + 8) {
            w.sweep("drain");
        }
        w.check("drain");
        assert!(
            w.st.iter().all(|s| *s != St::Clean),
            "seed {seed}: {clean} clean pages were left, and two rounds of the sweep with no use did not take them"
        );
        let _ = dropped_total;
    }
}

#[test]
fn a_page_used_after_the_aging_pass_survives_the_next_sweep() {
    let mut w = world();
    for p in 0..8 {
        w.supply(p);
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + p * 4096,
            Access::Read,
        )
        .unwrap();
    }
    let _ = w.a.take_batch();
    // the first step ages all eight (each was supplied: recent) and takes the accessed flag from their mappings; the flags were set when the pages were
    // mapped, which counts as a use, so they get a second chance; the second step ages them again, and nothing has been used since
    assert!(w.sweep("first").is_empty());
    assert!(
        w.accessed()[..8].iter().all(|a| *a == Some(false)),
        "the flags are clear"
    );
    assert!(w.sweep("second").is_empty());
    // page 3 is used: its next access takes the fault the cleared flag makes
    let before = kcore::reclaim::refaults();
    w.a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + 3 * 4096,
        Access::Read,
    )
    .unwrap();
    assert!(
        kcore::reclaim::refaults() > before,
        "an aged page's fault is counted"
    );
    w.recent[3] = true;
    assert_eq!(w.accessed()[3], Some(true));
    // the next steps take everything but page 3
    let mut gone = vec![];
    for _ in 0..2 {
        gone.extend(w.sweep("third"));
    }
    assert_eq!(
        gone,
        vec![0, 1, 2, 4, 5, 6, 7],
        "the used page stays, the others go"
    );
    assert_eq!(w.st[3], St::Clean);
    w.check("end");
}

/// T321 review 8: the idle loops' backoff. A batch that dropped nothing doubles the wait (from the least to the most), a batch that dropped something clears
/// it, and nothing is due before the wait is over.
#[test]
fn a_fruitless_idle_batch_backs_the_idle_harts_off_and_a_fruitful_one_clears_it() {
    use kcore::reclaim::{IdleBackoff, IDLE_BACKOFF_MAX_NS, IDLE_BACKOFF_MIN_NS};
    let b = IdleBackoff::new();
    assert!(b.due(0), "the first batch is due at once");
    let mut now = 1_000;
    b.done(now, 0);
    assert!(!b.due(now), "a fruitless batch makes the next wait");
    assert!(!b.due(now + IDLE_BACKOFF_MIN_NS - 1));
    assert!(b.due(now + IDLE_BACKOFF_MIN_NS));
    now += IDLE_BACKOFF_MIN_NS;
    b.done(now, 0);
    assert!(
        !b.due(now + 2 * IDLE_BACKOFF_MIN_NS - 1),
        "the wait doubled"
    );
    assert!(b.due(now + 2 * IDLE_BACKOFF_MIN_NS));
    for _ in 0..40 {
        now += IDLE_BACKOFF_MAX_NS;
        b.done(now, 0);
    }
    assert!(!b.due(now + IDLE_BACKOFF_MAX_NS - 1));
    assert!(
        b.due(now + IDLE_BACKOFF_MAX_NS),
        "the wait stops at the most"
    );
    b.done(now, 3);
    assert!(b.due(now), "a batch that dropped pages clears the backoff");
    b.done(now, 0);
    assert!(
        !b.due(now + IDLE_BACKOFF_MIN_NS - 1) && b.due(now + IDLE_BACKOFF_MIN_NS),
        "and the next wait starts from the least again"
    );
}
