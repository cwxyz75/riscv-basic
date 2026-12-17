//! IOL5 (OD410 (4), the scan review of 2026-12-16): the walks of the vector route table (`kcore::iovec::Vectors`) and of the interrupt identities
//! (`kcore::msiid::MsiIds`) are of what they are about, not of the table. `kcore::iovec::steps()` counts the route entries a walk visits and
//! `kcore::msiid::steps()` the identity slots and bitmap words (feature `count-visits`, on in this crate's tests): a domain's teardown visits the same number
//! on a table built for 1 hart and on one built for 64 harts of 2047 identities, whatever the number of routes and identities.
//!
//! Each was written first, and fails (does not build) without the indexes; `a_scan_of_the_table_is_counted` is the negative control: a walk of the table (the places of a wired route) visits every identity, and the counter says so.
use kcore::iodomain::DomainId;
use kcore::iovec::{Harts, RState, Vectors};
use kcore::job::JobId;
use kcore::msiid::{MsiIds, Place, Route, Slot};

/// `harts` harts that are all usable; the calling one is hart 0.
struct H {
    harts: u16,
}

impl Harts for H {
    fn here(&self) -> Option<u16> {
        Some(0)
    }
    fn usable(&self, f: u16) -> bool {
        f < self.harts
    }
    fn leaving(&self, _f: u16) -> bool {
        false
    }
    fn open_here(&mut self, _id: u16) {}
    fn ask(&mut self, _f: u16) {}
    fn file_page(&self, f: u16) -> u64 {
        0x2800_0000 + u64::from(f) * 4096
    }
}

/// A memory that holds nothing: the leaks of routes read no file.
struct M;
impl iommucore::PhysMem64 for M {
    fn read(&self, _: u64) -> u64 {
        0
    }
    fn write(&self, _: u64, _: u64) {}
    fn fetch_or(&self, _: u64, _: u64) -> u64 {
        0
    }
    fn fetch_and(&self, _: u64, _: u64) -> u64 {
        0
    }
}

/// The visits of both tables so far.
fn visits() -> u64 {
    kcore::iovec::steps() + kcore::msiid::steps()
}

/// A table of `harts` harts of `num_ids` identities, with the routes the kernel makes for it (twice the identities).
fn table(harts: u16, num_ids: u32) -> (MsiIds, Vectors) {
    let ids = MsiIds::new(usize::from(harts), num_ids).unwrap();
    let vecs = Vectors::new(usize::from(harts) * num_ids as usize * 2).unwrap();
    (ids, vecs)
}

/// What a domain of eight routes costs to tear down on a table (the machine's size): the visits of `domain_gone`, then of the retires of its identities (the most of
/// one retire), then of `domain_released` and the eight `take_spent_term`.
fn teardown(harts: u16, num_ids: u32) -> (u64, u64, u64, u64) {
    let (mut ids, mut vecs) = table(harts, num_ids);
    let mut h = H { harts };
    // (a domain of generation 1 in slot 0, and one of generation 2 in slot 1, whose routes sit among the first's in the table)
    let d = DomainId::from_raw(1 << 32 | 1);
    let other = DomainId::from_raw(2 << 32 | 2);
    let mut mine = Vec::new();
    for k in 0..8u16 {
        let v = vecs
            .grant_begin(&mut ids, &mut h, d, k, JobId::ROOT)
            .unwrap();
        mine.push(v);
        vecs.grant_begin(&mut ids, &mut h, other, k, JobId::ROOT)
            .unwrap();
    }
    for v in &mine {
        // (its hart opens the identity)
        for (p, s) in ids.places_of(Route::Vector(v.n)).collect::<Vec<_>>() {
            if matches!(s, Slot::Opening { .. }) {
                ids.opened(p).unwrap();
            }
        }
    }
    let before = visits();
    vecs.domain_gone(&mut ids, &mut h, d);
    let gone = visits() - before;
    // (every route of the domain is dead, its identities Retiring: the harts retire them, one at a time)
    let mut retire_most = 0;
    let mut spent = 0;
    for v in &mine {
        assert_eq!(vecs.state(*v), Some(RState::Dead));
        for (p, s) in ids.places_of(Route::Vector(v.n)).collect::<Vec<_>>() {
            assert!(matches!(s, Slot::Retiring { .. }));
            let before = visits();
            ids.retired(p).unwrap();
            if vecs.retired(&ids, v.n) {
                spent += 1;
            }
            retire_most = retire_most.max(visits() - before);
        }
    }
    assert_eq!(
        spent, 8,
        "every route is spent once its identities are free"
    );
    let before = visits();
    assert_eq!(vecs.domain_released(d, [7, 8]), None, "routes are left");
    let mut told = Vec::new();
    while let Some((_, last)) = vecs.take_spent_term() {
        vecs.credited();
        told.extend(last);
    }
    let taken = visits() - before;
    assert_eq!(
        told,
        vec![[7, 8]],
        "the last route says the domain is over, once"
    );
    assert_eq!(vecs.counts().used, 8, "the other domain's routes are left");
    vecs.audit().unwrap();
    ids.audit().unwrap();
    (gone, retire_most, taken, vecs.settling())
}

/// The negative control: `places_of` a route that is not a vector's is a scan of every identity, and the counter sees it.
fn a_sliced_walk_survives_its_cursor_route_leaving_and_is_bounded() {
    let (mut ids, mut vecs) = table(8, 255);
    let mut h = H { harts: 8 };
    let d = DomainId::from_raw(1 << 32 | 1);
    let e = DomainId::from_raw(2 << 32 | 2);
    let mine: Vec<_> = (0..200u16)
        .map(|k| {
            vecs.grant_begin(&mut ids, &mut h, d, k, JobId::ROOT)
                .unwrap()
        })
        .collect();
    let others: Vec<_> = (0..200u16)
        .map(|k| {
            vecs.grant_begin(&mut ids, &mut h, e, k, JobId::ROOT)
                .unwrap()
        })
        .collect();
    let mut c = kcore::iovec::DomainCursor::default();
    let bound = 4 * kcore::iovec::ROUTE_SLICE as u64 + 4;
    let before = kcore::iovec::steps();
    assert!(vecs.domain_gone_step(&mut ids, &mut h, d, &mut c));
    assert!(
        kcore::iovec::steps() - before <= bound,
        "a hold looked at too much"
    );
    // (the list is last grant first: the 64 last are ended, and the cursor is at the 65th from the last, index 135: it is cancelled, retired and given back)
    let cursor = mine[135];
    assert_eq!(vecs.state(cursor), Some(RState::Granting));
    vecs.grant_cancel(&mut ids, &mut h, cursor);
    for (p, s) in ids.places_of(Route::Vector(cursor.n)).collect::<Vec<_>>() {
        if matches!(s, Slot::Opening { .. }) {
            ids.opened(p).unwrap();
        }
    }
    vecs.domain_released(d, [1, 2]);
    for (p, s) in ids.places_of(Route::Vector(cursor.n)).collect::<Vec<_>>() {
        assert!(matches!(s, Slot::Retiring { .. }), "{s:?}");
        ids.retired(p).unwrap();
        vecs.retired(&ids, cursor.n);
    }
    assert!(
        vecs.take_spent_term().is_some(),
        "the cursor's route is given back"
    );
    vecs.credited();
    loop {
        let before = kcore::iovec::steps();
        let more = vecs.domain_gone_step(&mut ids, &mut h, d, &mut c);
        assert!(
            kcore::iovec::steps() - before <= bound,
            "a hold looked at too much"
        );
        if !more {
            break;
        }
    }
    for (k, v) in mine.iter().enumerate() {
        if k != 135 {
            assert_eq!(
                vecs.state(*v),
                Some(RState::Dead),
                "route {k} of the domain ended"
            );
        }
    }
    for v in &others {
        assert_eq!(
            vecs.state(*v),
            Some(RState::Granting),
            "the other domain's routes are untouched"
        );
    }
    // (leaks, the same walk)
    let mut c = kcore::iovec::DomainCursor::default();
    let mut steps = 0;
    while vecs.domain_leaked_step(&M, e, &mut c) {
        steps += 1;
        assert!(steps < 10, "the walk does not end");
    }
    assert!(steps >= 2, "200 routes take more than one hold");
    for v in &others {
        assert_ne!(vecs.state(*v), Some(RState::Granting));
    }
    vecs.audit().unwrap();
    ids.audit().unwrap();
}

fn a_scan_of_the_table_is_counted() {
    let (ids, _) = table(64, 2047);
    let before = kcore::msiid::steps();
    let n = ids.places_of(Route::Wired(5)).count();
    let visited = kcore::msiid::steps() - before;
    assert_eq!(n, 0);
    assert!(
        visited >= 64 * 2000,
        "a scan of 64 x 2047 identities visited only {visited}: the counter does not see it"
    );
}

fn a_domains_teardown_visits_its_own_routes_whatever_the_table() {
    let small = teardown(1, 63);
    let big = teardown(64, 2047);
    assert_eq!(
        small, big,
        "domain_gone, a retire, domain_released with the takes: the same visits on a table of 1 hart x 63 and of 64 harts x 2047 identities"
    );
    // (and few: a route is visited once by each walk, and an identity or two with it)
    assert!(small.0 <= 8 * 8, "domain_gone visited {} entries", small.0);
    assert!(small.1 <= 3, "a retire visited {} identities", small.1);
    assert!(small.2 <= 8 * 6, "the takes visited {} entries", small.2);
    assert_eq!(
        small.3, 0,
        "nothing is settling: the other domain's routes are granting"
    );
}

/// An identity taken on a hart whose file has one free, at the far end from the cursor, is found in the bitmap's few words: `MsiIds::take` is not a walk of the
/// 2,046 identities of a file.
fn an_identity_at_the_far_end_of_a_file_is_found_in_a_few_visits() {
    let (mut ids, _) = table(4, 2047);
    let hart = 3;
    let mut taken = Vec::new();
    while let Some(id) = ids.alloc(hart, Route::Wired(5)) {
        taken.push(id);
    }
    assert_eq!(taken.len(), 2046, "every identity of the hart");
    // (the cursor is back at the start, and the one that is freed is the last)
    let last = *taken.last().unwrap();
    let p = Place { hart, id: last };
    ids.end(p).unwrap();
    ids.retired(p).unwrap();
    let before = kcore::msiid::steps();
    let got = ids.alloc(hart, Route::Wired(6)).unwrap();
    let visited = kcore::msiid::steps() - before;
    assert_eq!(got, last, "the only free identity");
    assert!(
        visited <= 40,
        "an identity taken at the far end of a hart's file visited {visited} words (a walk of the file visits about 2,046)"
    );
    ids.audit().unwrap();
}

/// `grant_begin` pops the queue of free routes: one free route at the far end of a table of 100,000 is found in a few visits.
fn a_grant_takes_the_free_route_at_the_far_end_in_a_few_visits() {
    let routes = 100_000;
    let mut ids = MsiIds::with_routes(64, 2047, routes).unwrap();
    let mut vecs = Vectors::new(routes).unwrap();
    let mut h = H { harts: 64 };
    let d = DomainId::from_raw(1 << 32 | 1);
    let mut all = Vec::new();
    for k in 0..routes {
        all.push(
            vecs.grant_begin(&mut ids, &mut h, d, (k % 2048) as u16, JobId::ROOT)
                .unwrap(),
        );
    }
    assert!(
        vecs.grant_begin(&mut ids, &mut h, d, 0, JobId::ROOT)
            .is_err(),
        "no free route"
    );
    // one route, the last of the table, is freed: ended, its identities retired, its charge given back
    let v = *all.last().unwrap();
    vecs.grant_cancel(&mut ids, &mut h, v);
    for (p, _) in ids.places_of(Route::Vector(v.n)).collect::<Vec<_>>() {
        ids.retired(p).unwrap();
        vecs.retired(&ids, v.n);
    }
    assert!(vecs.take_spent().is_some());
    let before = visits();
    let again = vecs
        .grant_begin(&mut ids, &mut h, d, 1, JobId::ROOT)
        .unwrap();
    let visited = visits() - before;
    assert_eq!(again.n, v.n, "the only free route");
    assert_ne!(again.gen, v.gen, "its generation moved on");
    assert!(
        visited <= 40,
        "a grant of the only free route of {routes} visited {visited} entries"
    );
    vecs.audit().unwrap();
    ids.audit().unwrap();
}

/// The route a sliced walk of the ending stopped at leaks (a walk of the leaks, a hold, took it off the domain's list, its domain still named): the next hold of the
/// ending starts again at the head, and ends the routes after it (a cursor on a leaked route would read its cleared link, and end the walk with them granting).
fn a_sliced_walk_survives_its_cursor_route_leaking() {
    let (mut ids, mut vecs) = table(8, 255);
    let mut h = H { harts: 8 };
    let d = DomainId::from_raw(1 << 32 | 1);
    let mine: Vec<_> = (0..200u16)
        .map(|k| {
            vecs.grant_begin(&mut ids, &mut h, d, k, JobId::ROOT)
                .unwrap()
        })
        .collect();
    let mut c = kcore::iovec::DomainCursor::default();
    assert!(vecs.domain_gone_step(&mut ids, &mut h, d, &mut c));
    // (the list is last grant first: the 64 last are ended; the next hold of the leaks leaks the 64 before them, the cursor's route among them)
    let mut l = kcore::iovec::DomainCursor::default();
    assert!(vecs.domain_leaked_step(&M, d, &mut l));
    assert_eq!(vecs.state(mine[135]), Some(RState::Leaked));
    assert_eq!(vecs.state(mine[71]), Some(RState::Granting));
    while vecs.domain_gone_step(&mut ids, &mut h, d, &mut c) {}
    for (k, v) in mine.iter().enumerate().take(72) {
        assert_eq!(
            vecs.state(*v),
            Some(RState::Dead),
            "route {k}, after the cursor's leaked, ended"
        );
    }
    vecs.audit().unwrap();
    ids.audit().unwrap();
}

/// The settle of the moves a hart's evacuation owes (`next_to_settle`) pops the routes the evacuation named, and reads no table: on a table of 1,000 routes and on one
/// of 100,000 (the same eight granted), the visits are the entries pushed, and an idle call visits none.
fn the_settle_of_moves_visits_what_was_pushed_not_the_table() {
    let mut per_size = Vec::new();
    for routes in [1_000usize, 100_000] {
        let mut ids = MsiIds::with_routes(4, 2047, routes).unwrap();
        let mut vecs = Vectors::new(routes).unwrap();
        let mut h = H { harts: 4 };
        let d = DomainId::from_raw(1 << 32 | 1);
        // (eight routes are granted, all placed on hart 0, the calling one: the rest of the table is free)
        for k in 0..8u16 {
            vecs.grant_begin(&mut ids, &mut h, d, k, JobId::ROOT)
                .unwrap();
        }
        let before = visits();
        assert_eq!(vecs.next_to_settle(&ids), None);
        assert_eq!(
            visits() - before,
            0,
            "an idle settle visits nothing ({routes} routes)"
        );
        // hart 0 goes offline: every route on it is moved or placed again, and named to the settle
        let mut named = 0;
        ids.evacuate(
            0,
            |g| g != 0,
            |c| {
                vecs.note_evacuated(&c);
                named += 1;
            },
        )
        .unwrap();
        let before = visits();
        // (the routes are Granting, not Live: each entry is popped and dropped)
        assert_eq!(vecs.next_to_settle(&ids), None);
        let popped = visits() - before;
        assert!(popped <= named, "{popped} visits for {named} changes");
        let before = visits();
        assert_eq!(vecs.next_to_settle(&ids), None);
        assert_eq!(visits() - before, 0, "the stack is empty after it");
        vecs.audit().unwrap();
        per_size.push((named, popped));
    }
    assert!(
        per_size[0].0 > 0 && per_size[0].0 == per_size[0].1,
        "each change is named and popped once: {per_size:?}"
    );
    assert_eq!(
        per_size[0], per_size[1],
        "the same work on a table of 100x the routes"
    );
}

/// A route that is freed while it is on the settle stack keeps its place on it: the routes pushed before it are still found (the stack's links run through it).
fn a_freed_route_keeps_its_place_on_the_settle_stack() {
    let (mut ids, mut vecs) = table(4, 255);
    let mut h = H { harts: 4 };
    let d = DomainId::from_raw(1 << 32 | 1);
    let v: Vec<_> = (0..3u16)
        .map(|k| {
            vecs.grant_begin(&mut ids, &mut h, d, k, JobId::ROOT)
                .unwrap()
        })
        .collect();
    // (an evacuation names all three: the stack is the last first)
    let at = Place { hart: 0, id: 2 };
    for x in &v {
        vecs.note_evacuated(&kcore::msiid::Evacuated::Cancelled {
            route: Route::Vector(x.n),
            at,
        });
    }
    // (the middle one is cancelled, its identities opened, retired, and the route given back, before any settle)
    let mid = v[1];
    vecs.grant_cancel(&mut ids, &mut h, mid);
    for (p, s) in ids.places_of(Route::Vector(mid.n)).collect::<Vec<_>>() {
        if matches!(s, Slot::Opening { .. }) {
            ids.opened(p).unwrap();
        }
    }
    for (p, _) in ids.places_of(Route::Vector(mid.n)).collect::<Vec<_>>() {
        ids.retired(p).unwrap();
        vecs.retired(&ids, mid.n);
    }
    assert!(vecs.take_spent_term().is_some());
    vecs.credited();
    assert_eq!(vecs.state(mid), None, "the route is free");
    vecs.audit().unwrap();
    assert_eq!(vecs.next_to_settle(&ids), None);
    vecs.audit().unwrap();
}

/// The counters are the process's (a static, as `kcore::fmap::visits`'s is), so the three checks run one after the other in one test, not in the test harness's
/// parallel threads.
#[test]
fn the_walks_of_the_route_and_identity_tables_are_of_what_they_are_about() {
    a_scan_of_the_table_is_counted();
    a_sliced_walk_survives_its_cursor_route_leaving_and_is_bounded();
    a_sliced_walk_survives_its_cursor_route_leaking();
    a_domains_teardown_visits_its_own_routes_whatever_the_table();
    an_identity_at_the_far_end_of_a_file_is_found_in_a_few_visits();
    a_grant_takes_the_free_route_at_the_far_end_in_a_few_visits();
    the_settle_of_moves_visits_what_was_pushed_not_the_table();
    a_freed_route_keeps_its_place_on_the_settle_stack();
}
