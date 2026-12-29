//! EPL1: the bindings of a port that outlives its waits, against a reference: after any sequence of changes the port holds exactly what
//! the entries want (but for objects that are gone), every binding's key names its entry, no key is used twice, and an entry that wants
//! what it has makes no call on the port.

use std::collections::{BTreeMap, BTreeSet};
use waitcore::bindset::{Bindings, NoRoom, Watch};
use waitcore::Bound;

#[derive(Default)]
struct Port {
    bound: BTreeMap<u64, Watch>,
    used: BTreeSet<u64>,
    /// Objects whose handle is closed: their bindings ended with it, and none can be made.
    gone: BTreeSet<u64>,
    room: usize,
    calls: usize,
}

fn rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn the_port_holds_what_the_entries_want() {
    let port = std::cell::RefCell::new(Port {
        room: 12,
        ..Port::default()
    });
    let mut b: Bindings<u32> = Bindings::new();
    let mut want: BTreeMap<u32, Vec<Watch>> = BTreeMap::new();
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    let mut next_object = 100u64;
    let mut objects: Vec<u64> = (0..100).step_by(10).collect();
    for step in 0..20_000 {
        let id = (rng(&mut seed) % 6) as u32;
        let bind = |key: u64, w: Watch| {
            let mut p = port.borrow_mut();
            p.calls += 1;
            if p.gone.contains(&w.object) {
                return Bound::Gone;
            }
            if p.bound.len() == p.room {
                return Bound::NoRoom;
            }
            assert!(p.used.insert(key), "a key was used twice");
            p.bound.insert(key, w);
            Bound::Ok
        };
        let unbind = |key: u64| {
            let mut p = port.borrow_mut();
            p.calls += 1;
            p.bound.remove(&key);
        };
        match rng(&mut seed) % 8 {
            0 => {
                b.remove(id, unbind);
                want.remove(&id);
            }
            1 => {
                // a handle is closed: the kernel ends its bindings; the object that takes its place has a new value
                let i = (rng(&mut seed) % objects.len() as u64) as usize;
                let o = objects[i];
                let mut p = port.borrow_mut();
                p.gone.insert(o);
                p.bound.retain(|_, w| w.object != o);
                objects[i] = next_object;
                next_object += 1;
            }
            kind => {
                let mut list: Vec<Watch> = Vec::new();
                if kind == 2 {
                    list = want.get(&id).cloned().unwrap_or_default();
                } else {
                    for _ in 0..rng(&mut seed) % 4 {
                        let w = Watch {
                            object: objects[(rng(&mut seed) % objects.len() as u64) as usize],
                            mask: (rng(&mut seed) % 3) as u32,
                            edge: rng(&mut seed).is_multiple_of(2),
                        };
                        if !list.contains(&w) {
                            list.push(w);
                        }
                    }
                }
                // (unchanged, all of it bound)
                let settled = want.get(&id) == Some(&list)
                    && list.iter().all(|w| {
                        let p = port.borrow();
                        w.mask == 0
                            || p.bound
                                .iter()
                                .any(|(&k, h)| h == w && b.owner(k) == Some(id))
                    });
                let before = port.borrow().calls;
                let r = b.set(id, &list, bind, unbind);
                if settled {
                    assert_eq!(port.borrow().calls, before, "step {step}: nothing changed");
                }
                want.insert(id, list.clone());
                let p = port.borrow();
                let mine: Vec<Watch> = p
                    .bound
                    .iter()
                    .filter(|(&k, _)| b.owner(k) == Some(id))
                    .map(|(_, &w)| w)
                    .collect();
                for w in &mine {
                    assert!(list.contains(w), "step {step}: bound and not wanted");
                }
                match r {
                    Ok(()) => {
                        for w in &list {
                            assert!(
                                w.mask == 0 || p.gone.contains(&w.object) || mine.contains(w),
                                "step {step}: wanted and not bound"
                            );
                        }
                    }
                    Err(NoRoom) => assert_eq!(p.bound.len(), p.room),
                }
            }
        }
        for &key in port.borrow().bound.keys() {
            assert!(b.owner(key).is_some(), "step {step}: a binding nobody owns");
        }
    }
}

/// The kind of a binding is the watch's own, never the mask's: a watch that says `edge` is handed to `bind` as edge, and one on the very same object and bits that does not is handed as
/// level (the user signals, bits 24 to 31, are used by other objects: SHUT_RD, a UDP socket's error), each under its own key.
#[test]
fn a_watch_is_edge_only_when_it_says_so_whatever_its_bits() {
    let mut b: Bindings<u32> = Bindings::new();
    let user_bits = 1u32 << 24 | 1 << 25;
    let level = Watch {
        object: 7,
        mask: user_bits,
        edge: false,
    };
    let edge = Watch {
        edge: true,
        ..level
    };
    let mut seen: Vec<(u64, Watch)> = Vec::new();
    b.set(
        1,
        &[level, edge],
        |k, w| {
            seen.push((k, w));
            Bound::Ok
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(seen.len(), 2, "two watches, two bindings");
    assert!(seen.iter().any(|(_, w)| *w == level && !w.edge));
    assert!(seen.iter().any(|(_, w)| *w == edge && w.edge));
    // (unchanged: nothing is bound again)
    let before = seen.len();
    b.set(
        1,
        &[level, edge],
        |k, w| {
            seen.push((k, w));
            Bound::Ok
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(seen.len(), before);
}
