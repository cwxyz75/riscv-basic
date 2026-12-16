//! The service directory against a reference: a plain map of names to (listener, stale), views as plain
//! sets, every answer recomputed. Covers: no hijacking, stale replacement, hidden names that look like
//! missing ones, views that only narrow, and the name rules.
use std::collections::{BTreeMap, BTreeSet};
use svc::directory::{entry_bytes, valid_name, NAME_ENTRY_BYTES};
use svc::{AccountId, Accounts, Always, Budget, Directory, Limits, Lookup, Refuse, View, ROOT};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn name(rng: &mut Rng) -> Vec<u8> {
    format!("svc{}", rng.below(12)).into_bytes()
}

#[test]
fn random_walk_against_the_reference() {
    for seed in 1..200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut dir: Directory<u32> = Directory::new();
        let mut acc = Accounts::new(Limits::NONE);
        let payers: Vec<AccountId> = (0..3)
            .map(|_| acc.open(&mut Always, ROOT, Limits::NONE).unwrap())
            .collect();
        let mut model: BTreeMap<Vec<u8>, (u32, bool)> = BTreeMap::new();
        // a few views, each with the set it should mean
        let mut views: Vec<(View, Option<BTreeSet<Vec<u8>>>)> = vec![(View::all(), None)];
        let mut next_listener = 1u32;
        for step in 0..300 {
            let n = name(&mut rng);
            match rng.below(7) {
                0 | 1 => {
                    let l = next_listener;
                    next_listener += 1;
                    let payer = payers[rng.below(3) as usize];
                    let r = dir.publish(&n, l, payer, &mut acc, &mut Always);
                    match model.get(&n) {
                        Some((_, false)) => {
                            assert_eq!(r, Err(Refuse::Invalid), "seed {seed} step {step}: hijack")
                        }
                        Some(&(old, true)) => {
                            assert_eq!(
                                r.map(|g| g.map(|g| g.listener)),
                                Ok(Some(old)),
                                "seed {seed} step {step}: stale replaced"
                            );
                            model.insert(n, (l, false));
                        }
                        None => {
                            assert_eq!(r, Ok(None));
                            model.insert(n, (l, false));
                        }
                    }
                }
                2 => {
                    let r = dir.unpublish(&n, &mut acc);
                    assert_eq!(r.map(|g| g.listener), model.remove(&n).map(|e| e.0));
                }
                3 => {
                    dir.mark_stale(&n);
                    if let Some(e) = model.get_mut(&n) {
                        e.1 = true;
                    }
                }
                4 => {
                    // narrow a random view to a random subset of what it allows (and sometimes ask for more)
                    let (v, set) = views[rng.below(views.len() as u64) as usize].clone();
                    let want: Vec<Vec<u8>> = (0..rng.below(5)).map(|_| name(&mut rng)).collect();
                    let refs: Vec<&[u8]> = want.iter().map(|w| w.as_slice()).collect();
                    let allowed = |w: &Vec<u8>| set.as_ref().is_none_or(|s| s.contains(w));
                    let r = v.restrict(&refs);
                    if want.iter().all(allowed) {
                        let nv = r.expect("a subset is a valid view");
                        views.push((nv, Some(want.iter().cloned().collect())));
                    } else {
                        assert_eq!(
                            r.err(),
                            Some(Refuse::Invalid),
                            "seed {seed} step {step}: a view cannot grant more"
                        );
                    }
                }
                _ => {}
            }
            // every view answers every name exactly as the reference says
            for (v, set) in &views {
                for i in 0..12 {
                    let nm = format!("svc{i}").into_bytes();
                    let inview = set.as_ref().is_none_or(|s| s.contains(&nm));
                    let want = match model.get(&nm) {
                        _ if !inview => Err(Lookup::NotFound),
                        None => Err(Lookup::NotFound),
                        Some(&(_, true)) => Err(Lookup::Unavailable),
                        Some(&(l, false)) => Ok(l),
                    };
                    assert_eq!(
                        dir.lookup(v, &nm).copied(),
                        want,
                        "seed {seed} step {step}: lookup {i}"
                    );
                }
                let listed: Vec<Vec<u8>> = model
                    .keys()
                    .filter(|k| set.as_ref().is_none_or(|s| s.contains(*k)))
                    .cloned()
                    .collect();
                assert_eq!(
                    dir.list_after(v, b"", usize::MAX),
                    listed,
                    "seed {seed} step {step}: list"
                );
            }
            assert_eq!(dir.len(), model.len());
        }
    }
}

fn pool() -> (Accounts, Budget) {
    (Accounts::new(Limits::NONE), Budget::new(usize::MAX))
}

#[test]
fn names_are_checked() {
    assert!(valid_name(b"memfs"));
    assert!(valid_name(b"net.stack-1"));
    assert!(!valid_name(b""));
    assert!(!valid_name(b"a/b"));
    assert!(!valid_name(b"has space"));
    assert!(!valid_name(b"nul\0"));
    // a file name's length (255), not the 64 of the first registry
    assert!(valid_name(&[b'x'; 65]));
    assert!(valid_name(&[b'x'; 255]));
    assert!(!valid_name(&[b'x'; 256]));
    let (mut acc, mut room) = pool();
    let mut d: Directory<u32> = Directory::new();
    assert_eq!(
        d.publish(b"a/b", 1, ROOT, &mut acc, &mut room),
        Err(Refuse::Invalid)
    );
    assert_eq!(
        d.publish(&[b'y'; 256], 1, ROOT, &mut acc, &mut room),
        Err(Refuse::Invalid)
    );
    d.publish(&[b'y'; 255], 1, ROOT, &mut acc, &mut room)
        .unwrap();
    // an existing name still behaves
    d.publish(b"n0", 2, ROOT, &mut acc, &mut room).unwrap();
    assert_eq!(
        d.publish(b"n0", 9, ROOT, &mut acc, &mut room),
        Err(Refuse::Invalid)
    );
}

#[test]
fn a_names_charge_is_its_payers_and_bounds_only_the_payer() {
    let mut acc = Accounts::new(Limits::NONE);
    let limited = Limits {
        held_bytes: 8192,
        ..Limits::NONE
    };
    let small = acc.open(&mut Always, ROOT, limited).unwrap();
    let free = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    let mut d: Directory<u32> = Directory::new();
    // each name `nNNN` is 4 bytes: charged 2 * 4 + 64 = 72
    let each = entry_bytes(b"n000") as usize;
    assert_eq!(each, 2 * 4 + NAME_ENTRY_BYTES);
    let base = acc.usage(small).unwrap().1 as usize;
    let fits = (8192 - base) / each;
    for i in 0..fits {
        d.publish(
            format!("n{i:03}").as_bytes(),
            i as u32,
            small,
            &mut acc,
            &mut Always,
        )
        .unwrap();
    }
    assert_eq!(
        d.publish(b"n999", 999, small, &mut acc, &mut Always),
        Err(Refuse::Quota)
    );
    assert_eq!(d.len(), fits, "a refusal changes nothing");
    assert_eq!(acc.usage(small).unwrap().1 as usize, base + fits * each);
    // an account with no limit of its own publishes ten thousand
    for i in 0..10_000u32 {
        d.publish(
            format!("free{i}").as_bytes(),
            100_000 + i,
            free,
            &mut acc,
            &mut Always,
        )
        .unwrap();
    }
    assert_eq!(d.len(), fits + 10_000);
    // an unpublish credits
    d.unpublish(b"n000", &mut acc).unwrap();
    d.publish(b"n999", 999, small, &mut acc, &mut Always)
        .unwrap();
}

#[test]
fn a_heap_without_room_refuses_and_changes_nothing() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut d: Directory<u32> = Directory::new();
    // (what the first publish asks: the name's bytes and the nodes of the two maps, as blocks; the budget holds exactly that)
    let mut probe = Budget::new(1 << 20);
    Directory::<u32>::new()
        .publish(b"a", 1, ROOT, &mut Accounts::new(Limits::NONE), &mut probe)
        .unwrap();
    let asked = (1 << 20) - probe.left();
    let mut room = Budget::new(asked);
    d.publish(b"a", 1, ROOT, &mut acc, &mut room).unwrap();
    assert_eq!(
        d.publish(b"b", 2, ROOT, &mut acc, &mut room),
        Err(Refuse::NoMemory)
    );
    assert_eq!(d.len(), 1);
    assert_eq!(acc.usage(ROOT).unwrap().1, entry_bytes(b"a"));
}

#[test]
fn a_republish_moves_the_charge() {
    let mut acc = Accounts::new(Limits::NONE);
    let old = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    let new = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    let mut d: Directory<u32> = Directory::new();
    d.publish(b"svc", 1, old, &mut acc, &mut Always).unwrap();
    let b = entry_bytes(b"svc");
    let (o0, n0) = (acc.usage(old).unwrap().1, acc.usage(new).unwrap().1);
    assert_eq!(
        d.publish(b"svc", 2, new, &mut acc, &mut Always),
        Err(Refuse::Invalid),
        "a live name is not taken"
    );
    d.mark_stale_listener(1);
    let gone = d.publish(b"svc", 2, new, &mut acc, &mut Always).unwrap();
    assert_eq!(gone.map(|g| (g.listener, g.payer)), Some((1, old)));
    assert_eq!(acc.usage(old).unwrap().1, o0 - b);
    assert_eq!(acc.usage(new).unwrap().1, n0 + b);
    // the new listener is the one found by its handle
    d.mark_stale_listener(1);
    assert_eq!(d.lookup(&View::all(), b"svc"), Ok(&2));
    d.mark_stale_listener(2);
    assert_eq!(d.lookup(&View::all(), b"svc"), Err(Lookup::Unavailable));
}

#[test]
fn a_payers_charge_keeps_its_account() {
    let mut acc = Accounts::new(Limits::NONE);
    let payer = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    let mut d: Directory<u32> = Directory::new();
    d.publish(b"svc", 1, payer, &mut acc, &mut Always).unwrap();
    // (its last connection is released: nothing else keeps it)
    assert_eq!(acc.close(payer), Err(Refuse::Invalid));
    let gone = d.unpublish(b"svc", &mut acc).unwrap();
    assert_eq!(gone.payer, payer);
    assert_eq!(acc.close(payer), Ok(()));
}

#[test]
fn a_views_names_are_charged_by_their_length() {
    let v = View::all().restrict(&[b"abc", b"de", b"abc"]).unwrap();
    assert_eq!(v.bytes() as usize, 3 + 2 + 2 * NAME_ENTRY_BYTES);
    assert_eq!(View::all().bytes(), 0);
}

#[test]
fn a_view_is_not_built_when_the_heap_has_no_room_for_it() {
    let mut probe = Budget::new(1 << 20);
    View::all().restrict_in(&[b"abc"], &mut probe).unwrap();
    let one = (1 << 20) - probe.left();
    let mut room = Budget::new(one);
    assert_eq!(
        View::all().restrict_in(&[b"abc", b"de"], &mut room).err(),
        Some(Refuse::NoMemory)
    );
    // (a `Budget` keeps what a refused ask had taken before its last part failed; the heap's probe frees every block it held)
    assert!(View::all()
        .restrict_in(&[b"abc"], &mut Budget::new(one))
        .is_ok());
}

#[test]
fn readdir_reads_one_page() {
    for total in [1_000usize, 10_000] {
        let (mut acc, mut room) = pool();
        let mut d: Directory<u32> = Directory::new();
        let mut names: Vec<Vec<u8>> = Vec::new();
        for i in 0..total {
            let n = format!("name{i:06}").into_bytes();
            d.publish(&n, i as u32, ROOT, &mut acc, &mut room).unwrap();
            names.push(n);
        }
        names.sort();
        let all = View::all();
        // a page from the middle
        let before = d.steps();
        let page = d.list_after(&all, &names[total / 2], 128);
        assert_eq!(page, names[total / 2 + 1..total / 2 + 129].to_vec());
        assert!(
            d.steps() - before <= 129,
            "{total}: one page, not every name"
        );
        // a restricted view of three names over all of them
        let view = all
            .restrict(&[b"name000007", b"name000003", b"name000500"])
            .unwrap();
        let before = d.steps();
        let page = d.list_after(&view, b"", 128);
        assert_eq!(
            page,
            vec![
                b"name000003".to_vec(),
                b"name000007".to_vec(),
                b"name000500".to_vec()
            ]
        );
        assert!(d.steps() - before <= 4, "{total}: the view's own names");
        // the pages in a loop yield every name once, in order, as a plain sorted list does
        let mut got = Vec::new();
        let mut cookie: Vec<u8> = Vec::new();
        loop {
            let page = d.list_after(&all, &cookie, 128);
            if page.is_empty() {
                break;
            }
            cookie = page.last().unwrap().clone();
            got.extend(page);
        }
        assert_eq!(got, names);
    }
}

#[test]
fn a_closed_listener_is_found_by_its_handle() {
    let mut cost = Vec::new();
    for total in [10usize, 10_000] {
        let (mut acc, mut room) = pool();
        let mut d: Directory<u32> = Directory::new();
        for i in 0..total {
            d.publish(
                format!("n{i}").as_bytes(),
                i as u32,
                ROOT,
                &mut acc,
                &mut room,
            )
            .unwrap();
        }
        let before = d.steps();
        d.mark_stale_listener(7);
        cost.push(d.steps() - before);
        for i in 0..total {
            let want = if i == 7 {
                Err(Lookup::Unavailable)
            } else {
                Ok(i as u32)
            };
            assert_eq!(
                d.lookup(&View::all(), format!("n{i}").as_bytes()).copied(),
                want
            );
        }
    }
    assert_eq!(cost[0], cost[1], "the same steps at 10 and at 10,000 names");
}

#[test]
fn a_hidden_name_is_indistinguishable_from_a_missing_one() {
    let (mut acc, mut room) = pool();
    let mut d: Directory<u32> = Directory::new();
    d.publish(b"secret", 1, ROOT, &mut acc, &mut room).unwrap();
    d.publish(b"open", 2, ROOT, &mut acc, &mut room).unwrap();
    d.mark_stale(b"secret");
    let v = View::all().restrict(&[b"open"]).unwrap();
    assert_eq!(
        d.lookup(&v, b"secret"),
        Err(Lookup::NotFound),
        "not even UNAVAILABLE leaks"
    );
    assert_eq!(d.lookup(&v, b"never-published"), Err(Lookup::NotFound));
    assert_eq!(d.lookup(&v, b"open"), Ok(&2));
    assert_eq!(d.list_after(&v, b"", 10), vec![b"open".to_vec()]);
    assert!(v.restrict(&[b"secret"]).is_err());
    assert!(v.restrict(&[b"open"]).is_ok());
    assert!(!v.is_all() && View::all().is_all());
}
