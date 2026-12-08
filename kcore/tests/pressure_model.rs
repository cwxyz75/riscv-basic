//! T320 (OD236 (4)): the memory-pressure level as a pure function, and the cell the ledger and the frame allocator write.
//!
//! * the level is **monotone in the available memory** (for a given previous level, more memory is never a worse level);
//! * **hysteresis**: a charge and a credit of one page at a mark, however often, change the level at most once;
//! * the marks come from the RAM (64 MiB to 128 GiB) and are in order, with a band above each;
//! * the ledger drives the cell: a job's charge towards the commit limit raises LOW then CRITICAL, a credit lowers it again, and every change of
//!   what is committed (a page, a kernel frame, the kernel's own charge) is noted;
//! * **the negative control**: thresholds with no hysteresis (`without_hysteresis`) flap under the same one-page alternation.
mod common;
use common::{Rng, SEEDS};
use kcore::job::{JobId, Jobs, Own, Resource};
use kcore::pressure::{available, next_level, Level, PressureCell, Thresholds};

const PAGE: u64 = 4096;

fn ram_sizes() -> Vec<u64> {
    // 64 MiB to 128 GiB, in pages, and sizes between that are not powers of two
    let mut v = Vec::new();
    let mut bytes = 64u64 << 20;
    while bytes <= 128 << 30 {
        v.push(bytes / PAGE);
        v.push(bytes / PAGE * 3 / 2 + 7);
        bytes <<= 1;
    }
    v
}

#[test]
fn the_marks_come_from_the_ram_and_are_in_order_with_a_band() {
    let mut last = Thresholds::for_ram(0);
    let mut sizes = ram_sizes();
    sizes.sort_unstable();
    for ram in sizes {
        let t = Thresholds::for_ram(ram);
        assert!(t.is_ordered(), "marks in order for {ram} pages: {t:?}");
        assert!(
            t.critical_enter < t.critical_exit,
            "a band above CRITICAL: {t:?}"
        );
        assert!(t.low_enter < t.low_exit, "a band above LOW: {t:?}");
        assert!(t.low_exit < ram, "the marks are inside the RAM: {t:?}");
        assert_eq!(t.low_enter, ram / 16, "LOW below a sixteenth of the RAM");
        assert_eq!(t.critical_enter, ram / 64, "CRITICAL below a sixty-fourth");
        assert!(t.low_enter >= last.low_enter, "bigger RAM, no smaller mark");
        last = t;
    }
    // no marks: no input is below them
    for avail in [0, 1, u64::MAX] {
        assert_eq!(
            next_level(&Thresholds::NONE, Level::Normal, avail),
            Level::Normal
        );
    }
}

#[test]
fn the_level_is_monotone_in_the_available_memory() {
    for ram in ram_sizes() {
        let t = Thresholds::for_ram(ram);
        for prev in [Level::Normal, Level::Low, Level::Critical] {
            let mut marks: Vec<u64> = vec![
                0,
                1,
                t.critical_enter.saturating_sub(1),
                t.critical_enter,
                t.critical_exit.saturating_sub(1),
                t.critical_exit,
                t.low_enter.saturating_sub(1),
                t.low_enter,
                t.low_exit.saturating_sub(1),
                t.low_exit,
                ram,
                u64::MAX,
            ];
            marks.sort_unstable();
            // from nothing up: the level never gets worse as the memory grows
            let mut before = Level::Critical;
            for &m in &marks {
                let l = next_level(&t, prev, m);
                assert!(
                    l <= before,
                    "more memory ({m}) is not a worse level: {l:?} after {before:?} (prev {prev:?}, {t:?})"
                );
                before = l;
            }
            assert_eq!(next_level(&t, prev, 0), Level::Critical, "nothing left");
            assert_eq!(next_level(&t, prev, u64::MAX), Level::Normal, "plenty");
        }
    }
}

/// A walk of the level through a sequence of available-memory readings: where it ended and how many times it changed.
fn walk(t: &Thresholds, start: Level, readings: impl Iterator<Item = u64>) -> (Level, u64) {
    let mut level = start;
    let mut changes = 0;
    for avail in readings {
        let l = next_level(t, level, avail);
        if l != level {
            changes += 1;
        }
        level = l;
    }
    (level, changes)
}

#[test]
fn one_page_back_and_forth_at_a_mark_does_not_flap() {
    for ram in ram_sizes() {
        let t = Thresholds::for_ram(ram);
        for mark in [t.low_enter, t.critical_enter, t.low_exit, t.critical_exit] {
            for start in [Level::Normal, Level::Low, Level::Critical] {
                // a charge of one page (mark - 1), a credit of one page (mark), a thousand times: the level may settle in the first
                // readings (from a level the mark is far from), and then it never changes again
                let reading = |i: u64| if i.is_multiple_of(2) { mark - 1 } else { mark };
                let (settled, _) = walk(&t, start, (0..4).map(reading));
                let (_, changes) = walk(&t, settled, (4..2000).map(reading));
                assert_eq!(
                    changes, 0,
                    "ram {ram}, mark {mark}, from {start:?}: the level flaps with {t:?}"
                );
            }
        }
    }
}

/// The negative control: with no hysteresis the same alternation flaps, so the test above would catch a kernel that dropped the band.
#[test]
fn without_the_band_the_level_flaps() {
    let t = Thresholds::for_ram(262_144).without_hysteresis();
    let mark = t.low_enter;
    let readings = (0..2000u64).map(|i| if i.is_multiple_of(2) { mark - 1 } else { mark });
    let (_, changes) = walk(&t, Level::Normal, readings);
    assert!(
        changes >= 1000,
        "no band: the level changes on every reading ({changes})"
    );
}

#[test]
fn a_level_is_left_only_at_its_exit_mark() {
    let t = Thresholds::for_ram(262_144);
    assert_eq!(next_level(&t, Level::Normal, t.low_enter), Level::Normal);
    assert_eq!(next_level(&t, Level::Normal, t.low_enter - 1), Level::Low);
    assert_eq!(next_level(&t, Level::Low, t.low_exit - 1), Level::Low);
    assert_eq!(next_level(&t, Level::Low, t.low_exit), Level::Normal);
    assert_eq!(
        next_level(&t, Level::Low, t.critical_enter - 1),
        Level::Critical
    );
    assert_eq!(
        next_level(&t, Level::Critical, t.critical_exit - 1),
        Level::Critical
    );
    // out of CRITICAL: to LOW, or past it to NORMAL when the memory is plentiful at once
    assert_eq!(next_level(&t, Level::Critical, t.critical_exit), Level::Low);
    assert_eq!(next_level(&t, Level::Critical, t.low_exit), Level::Normal);
    // straight to CRITICAL from NORMAL when the memory is gone at once
    assert_eq!(next_level(&t, Level::Normal, 0), Level::Critical);
}

#[test]
fn the_available_memory_is_the_smaller_input() {
    assert_eq!(available(10, 20), 10);
    assert_eq!(available(20, 10), 10);
    assert_eq!(available(u64::MAX, 7), 7);
}

/// Random charges and credits: the cell's level is always what the pure function says of the previous level and the reading.
#[test]
fn random_readings_follow_the_function() {
    let sizes = ram_sizes();
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1);
        let ram = sizes[rng.below(sizes.len() as u64) as usize];
        let t = Thresholds::for_ram(ram);
        let cell = PressureCell::new();
        cell.set_thresholds(t);
        let mut avail = ram;
        let mut prev = Level::Normal;
        for _ in 0..500 {
            // a charge or credit of a few pages, or a big jump
            let step = if rng.chance(10) {
                rng.below(ram)
            } else {
                rng.below(64)
            };
            avail = if rng.chance(50) {
                avail.saturating_sub(step)
            } else {
                (avail + step).min(ram)
            };
            cell.note_room(avail, avail);
            let want = next_level(&t, prev, avail);
            assert_eq!(
                cell.level(),
                want,
                "seed {seed}: cell and function agree at {avail} (was {prev:?})"
            );
            if avail < t.critical_enter {
                assert_eq!(cell.level(), Level::Critical);
            }
            if avail >= t.low_exit {
                assert_eq!(cell.level(), Level::Normal);
            }
            prev = cell.level();
        }
    }
}

#[test]
fn the_cell_takes_the_smaller_of_the_commit_and_the_frames() {
    let t = Thresholds::for_ram(65_536);
    let cell = PressureCell::new();
    assert_eq!(cell.level(), Level::Normal, "no marks, no inputs: normal");
    cell.set_thresholds(t);
    assert_eq!(cell.level(), Level::Normal, "inputs unknown: plenty");
    cell.note_room(1_000_000, 1_000_000);
    cell.note_frames(1_000_000);
    assert_eq!(cell.level(), Level::Normal);
    cell.note_frames(t.low_enter - 1);
    assert_eq!(cell.level(), Level::Low, "the frames alone are short");
    cell.note_frames(1_000_000);
    cell.note_room(t.critical_enter - 1, t.critical_enter - 1);
    assert_eq!(cell.level(), Level::Critical, "the commit alone is short");
    let changes = cell.changes();
    cell.note_room(t.critical_enter - 2, t.critical_enter - 2);
    assert_eq!(cell.changes(), changes, "no change, no count");
    cell.note_room(1_000_000, 1_000_000);
    assert_eq!(cell.level(), Level::Normal);
}

/// The ledger drives the cell: charges towards the commit limit raise LOW then CRITICAL, credits lower them, and each way commit changes is noted
/// (a job's pages, kernel frames, the kernel's own charge, a new limit).
#[test]
fn the_ledger_notes_every_change_of_the_commit() {
    let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
    let ram = 65_536u64;
    let t = Thresholds::for_ram(ram);
    cell.set_thresholds(t);
    let mut jobs = Jobs::new();
    jobs.set_pressure(cell);
    jobs.set_commit_limit(ram);
    // the heap at its target (LGS2: the input reads the machine's heap account; a heap short of its target is commit still to come)
    assert_eq!(jobs.machine().heap_top_up(TARGET), TARGET);
    assert_eq!(jobs.pressure_level(), Level::Normal);
    assert_eq!(cell.available(), ram - TARGET);
    let job = JobId::ROOT;
    // committed pages at which the room equals the LOW mark: still NORMAL; one page more is LOW
    let lowest_normal = ram - TARGET - t.low_enter;
    jobs.charge(job, Resource::Pages, lowest_normal).unwrap();
    assert_eq!(
        jobs.pressure_level(),
        Level::Normal,
        "room == the mark is not below it"
    );
    jobs.charge(job, Resource::Pages, 1).unwrap();
    assert_eq!(jobs.pressure_level(), Level::Low, "one page under the mark");
    // a credit of that page: still LOW (the band)
    jobs.credit(job, Resource::Pages, 1);
    assert_eq!(
        jobs.pressure_level(),
        Level::Low,
        "hysteresis: still LOW at the mark"
    );
    jobs.charge(job, Resource::Pages, 1).unwrap();
    // the kernel's own charge counts too
    let to_critical = (ram - jobs.committed()) - (t.critical_enter - 1);
    jobs.charge_own(Own::Heap, to_critical).unwrap();
    assert_eq!(
        jobs.pressure_level(),
        Level::Critical,
        "the kernel's own charge is committed memory"
    );
    jobs.credit_own(Own::Heap, to_critical);
    assert_eq!(
        jobs.pressure_level(),
        Level::Low,
        "back above CRITICAL's exit: LOW"
    );
    jobs.charge_frames(job, 8).unwrap();
    jobs.credit_frames(job, 8);
    assert_eq!(jobs.pressure_level(), Level::Low);
    // everything given back: NORMAL
    jobs.credit(job, Resource::Pages, lowest_normal + 1);
    assert_eq!(jobs.pressure_level(), Level::Normal);
    // a new limit is noted
    jobs.set_commit_limit(t.critical_enter - 1);
    assert_eq!(
        jobs.pressure_level(),
        Level::Critical,
        "a limit with no room left"
    );
    jobs.set_commit_limit(ram);
    assert_eq!(jobs.pressure_level(), Level::Normal);
    // a ledger with no cell is always NORMAL
    assert_eq!(Jobs::new().pressure_level(), Level::Normal);
}

/// Two writers (the ledger inside the ledger's gate, the leaf under `PALLOC`) on real threads: at quiescence the level is what the function says of the inputs
/// (the review's interleaving: a settle that read old inputs must not leave a stale level behind).
#[test]
fn two_writers_leave_the_level_the_function_says() {
    for round in 0..200u64 {
        let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
        let t = Thresholds::for_ram(65_536);
        cell.set_thresholds(t);
        let (a, b) = (
            std::thread::spawn(move || {
                let mut r = Rng::new(round + 1);
                for _ in 0..2000 {
                    let v = if r.chance(50) { 100 } else { 60_000 };
                    cell.note_room(v, v);
                }
                let v = if round % 2 == 0 { 100 } else { 60_000 };
                cell.note_room(v, v);
            }),
            std::thread::spawn(move || {
                let mut r = Rng::new(round + 77);
                for _ in 0..2000 {
                    cell.note_frames(if r.chance(50) { 200 } else { 60_000 });
                }
                cell.note_frames(if round % 3 == 0 { 200 } else { 60_000 });
            }),
        );
        a.join().unwrap();
        b.join().unwrap();
        let want = next_level(&t, cell.level(), cell.available());
        assert_eq!(cell.level(), want, "round {round}: a stale level");
    }
}

// ---- T343 (OD308): the heap's own transfers do not move the input ----

/// The heap as the kernel drives it (LGS2: its account is the machine's, `kcore::machine`, and the pressure input reads its ordinary headroom
/// itself): `rebalance` is `heap::rebalance` (top up to the target, credit the surplus, each one move of the commit and the account),
/// `consume` is a take of headroom under `HEAP` (real use, which the input sees at its next note), `refresh` is a note (`at_jobs` before LGS2).
struct Heap;

const TARGET: u64 = kcore::heapacct::HEADROOM_TARGET;

impl Heap {
    fn ordinary(jobs: &Jobs) -> u64 {
        jobs.machine().heap().ordinary()
    }
    fn refresh(&self, jobs: &mut Jobs) {
        jobs.machine().note();
    }
    fn rebalance(&mut self, jobs: &mut Jobs) {
        self.refresh(jobs);
        let o = Heap::ordinary(jobs);
        if o < TARGET {
            jobs.machine().heap_top_up(TARGET - o);
        } else if o > TARGET {
            jobs.machine().heap_surplus(TARGET);
        }
    }
}

/// Random commits, credits, heap consumption (the headroom used up and, later, freed back) and rebalances up and down: `available()` is unchanged
/// across every rebalance, and the old input (the room alone) is moved by them (so the check has teeth).
#[test]
fn a_rebalance_never_moves_the_available_memory() {
    let mut old_moved = 0u64;
    let mut checked = 0u64;
    for seed in 0..SEEDS {
        let mut r = Rng::new(seed);
        let ram = 65_536u64 << r.below(4);
        let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
        cell.set_thresholds(Thresholds::for_ram(ram));
        let mut jobs = Jobs::new();
        jobs.set_pressure(cell);
        jobs.set_commit_limit(ram);
        let mut heap = Heap;
        heap.rebalance(&mut jobs);
        let mut committed = 0u64;
        for _ in 0..400 {
            match r.below(6) {
                0 => {
                    let n = r.below(ram / 8).min(jobs.commit_room());
                    if jobs.charge(JobId::ROOT, Resource::Pages, n).is_ok() {
                        committed += n;
                    }
                }
                1 => {
                    let n = r.below(committed + 1);
                    jobs.credit(JobId::ROOT, Resource::Pages, n);
                    committed -= n;
                }
                2 => {
                    // the heap uses headroom (under `HEAP`, with no note): the input sees it at the next note
                    let k = r.below(Heap::ordinary(&jobs) + 1);
                    let _ = jobs.machine().heap().pay(k, kcore::palloc::Class::R);
                }
                3 => {
                    // frames the heap gave back become headroom again (a large run freed: above the high mark)
                    let n = r.below(2 * TARGET);
                    if jobs.charge_own(Own::Heap, n).is_ok() {
                        jobs.machine().heap().give_back(n);
                    }
                    // (the model charges them here; in the kernel they were charged as frames all along, and the input sees them at the next note)
                }
                _ => {
                    heap.refresh(&mut jobs);
                    let (a, room) = (cell.available(), cell.room());
                    heap.rebalance(&mut jobs);
                    assert_eq!(
                        cell.available(),
                        a,
                        "seed {seed}: a rebalance moved the input"
                    );
                    checked += 1;
                    if cell.room() != room {
                        old_moved += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 1000);
    assert!(
        old_moved > 100,
        "the room alone (today's input) must be moved by rebalances, or this test checks nothing: {old_moved}"
    );
}

/// SFU6: at `critical_enter - 1` with the headroom at 2046, a release that triggers a rebalance (about 1000 frames to the commit) stays CRITICAL.
#[test]
fn a_rebalance_does_not_lift_critical() {
    let ram = 65_536u64;
    let t = Thresholds::for_ram(ram);
    let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
    cell.set_thresholds(t);
    let mut jobs = Jobs::new();
    jobs.set_pressure(cell);
    jobs.set_commit_limit(ram);
    let mut heap = Heap;
    jobs.machine().heap_top_up(2046);
    assert_eq!(Heap::ordinary(&jobs), 2046);
    // commit until the input is one under the CRITICAL mark: room + 2046 - 1024 = critical_enter - 1
    let room = t.critical_enter - 1 + TARGET - 2046;
    jobs.charge(JobId::ROOT, Resource::Pages, jobs.commit_room() - room)
        .unwrap();
    assert_eq!(cell.available(), t.critical_enter - 1);
    assert_eq!(jobs.pressure_level(), Level::Critical);
    let changes = cell.changes();
    heap.rebalance(&mut jobs);
    assert_eq!(Heap::ordinary(&jobs), TARGET);
    assert_eq!(
        jobs.commit_room(),
        room + 2046 - TARGET,
        "the commit took the surplus"
    );
    assert_eq!(jobs.pressure_level(), Level::Critical);
    assert_eq!(cell.changes(), changes, "no level change, not even a blip");
    // and real memory leaving use does move it: pages credited past the exit mark
    jobs.credit(JobId::ROOT, Resource::Pages, t.critical_exit);
    assert_ne!(jobs.pressure_level(), Level::Critical);
}

/// Review: the charge side. Headroom below its target topped up while the input sits just above CRITICAL's mark: no dip, no level change.
#[test]
fn a_top_up_does_not_dip_into_critical() {
    let ram = 65_536u64;
    let t = Thresholds::for_ram(ram);
    let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
    cell.set_thresholds(t);
    let mut jobs = Jobs::new();
    jobs.set_pressure(cell);
    jobs.set_commit_limit(ram);
    let mut heap = Heap;
    jobs.machine().heap_top_up(600);
    // input = room + 600 - 1024 = critical_enter + 5 (NORMAL or LOW, not CRITICAL)
    let room = t.critical_enter + 5 + TARGET - 600;
    jobs.charge(JobId::ROOT, Resource::Pages, jobs.commit_room() - room)
        .unwrap();
    assert_ne!(jobs.pressure_level(), Level::Critical);
    let changes = cell.changes();
    heap.rebalance(&mut jobs);
    assert_eq!(Heap::ordinary(&jobs), TARGET);
    assert_eq!(cell.available(), t.critical_enter + 5);
    assert_eq!(cell.changes(), changes, "no dip, no level change");
}

/// SFU6 at both RAM sizes the ticket names (65536 and 16384 pages): the headroom rests at 2046 with the commit used up; `at_jobs`'s credit of the surplus
/// (the commit is short of it) moves no level, and the level then reaches CRITICAL by real use alone (at 16384 pages `critical_enter` is 256, below the
/// 1022 the float alone holds the input at, so without the credit CRITICAL is unreachable).
#[test]
fn a_surplus_credit_moves_no_level_and_critical_stays_reachable() {
    for ram in [65_536u64, 16_384] {
        let t = Thresholds::for_ram(ram);
        let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
        cell.set_thresholds(t);
        let mut jobs = Jobs::new();
        jobs.set_pressure(cell);
        jobs.set_commit_limit(ram);
        let mut heap = Heap;
        jobs.machine().heap_top_up(2046);
        // the commit used up
        jobs.charge(JobId::ROOT, Resource::Pages, jobs.commit_room())
            .unwrap();
        let level = jobs.pressure_level();
        let changes = cell.changes();
        // `at_jobs`: short of room for the surplus above the target, so rebalance
        assert!(jobs.commit_room() < Heap::ordinary(&jobs) - TARGET);
        heap.rebalance(&mut jobs);
        assert_eq!(Heap::ordinary(&jobs), TARGET);
        assert_eq!(
            jobs.commit_room(),
            2046 - TARGET,
            "the surplus is commit again"
        );
        assert_eq!(jobs.pressure_level(), level, "ram {ram}");
        assert_eq!(
            cell.changes(),
            changes,
            "ram {ram}: the credit moved no level"
        );
        // real use takes the rest of the way to CRITICAL
        let avail = cell.available();
        if avail >= t.critical_enter {
            jobs.charge(JobId::ROOT, Resource::Pages, avail - t.critical_enter + 1)
                .unwrap();
        }
        assert_eq!(jobs.pressure_level(), Level::Critical, "ram {ram}");
    }
}
