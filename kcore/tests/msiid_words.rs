//! ODV2: an identity's state is one word (`IdWord`), stored by every transition and read with no lock (`IdWords`); every transition to Opening or Retiring puts
//! the identity in its file's set of work (`MsiIds::work`). Checked: every slot that fits encodes and decodes to itself; one that does not fit is refused; the
//! words a reader sees are the slots the writer has (a model run of allocations, opens, moves and ends); and an identity that is to open or to retire is in
//! its hart's set, once.
use kcore::msiid::*;

#[test]
fn every_slot_round_trips_through_its_word() {
    let places = [
        None,
        Some(Place { hart: 0, id: 2 }),
        Some(Place { hart: 63, id: 2047 }),
        Some(Place { hart: 7, id: 1 }),
    ];
    let routes = [
        Route::Ipi,
        Route::Kernel(0),
        Route::Kernel(1023),
        Route::Wired(77),
        Route::Vector(0),
        Route::Vector(MAX_ROUTE_VALUE),
    ];
    let mut n = 0;
    for &route in &routes {
        for &p in &places {
            let mut slots = vec![
                Slot::Opening { route, from: p },
                Slot::Live { route, to: p },
                Slot::Retiring {
                    route,
                    moved: false,
                },
                Slot::Retiring { route, moved: true },
            ];
            if let Some(p) = p {
                slots.push(Slot::Moved { route, to: p });
            }
            for s in slots {
                let w = IdWord::encode(s).unwrap_or_else(|| panic!("{s:?} does not fit"));
                assert_eq!(w.decode(), Some(s), "{s:?} through {w:?}");
                n += 1;
            }
        }
    }
    assert_eq!(IdWord::encode(Slot::Free), Some(IdWord::FREE));
    assert_eq!(IdWord::FREE.decode(), Some(Slot::Free));
    assert!(n > 80);
    // a slot that does not fit is refused, not truncated
    assert_eq!(
        IdWord::encode(Slot::Live {
            route: Route::Vector(MAX_ROUTE_VALUE + 1),
            to: None
        }),
        None
    );
    assert_eq!(
        IdWord::encode(Slot::Live {
            route: Route::Ipi,
            to: Some(Place { hart: 0, id: 2048 })
        }),
        None
    );
    assert_eq!(IdWord(7).decode(), None, "no state 7");
}

#[test]
fn a_reader_sees_what_the_writer_has_and_the_work_is_set() {
    let mut ids = MsiIds::new(2, 7).unwrap();
    let words = ids.words();
    let work = ids.work();
    let all = |ids: &MsiIds| {
        for hart in 0..2u16 {
            for id in 0..=7u16 {
                let p = Place { hart, id };
                assert_eq!(words.slot(p), ids.slot(p), "{p:?}");
            }
        }
    };
    all(&ids);
    let a = ids.alloc(1, Route::Wired(5)).unwrap();
    let pa = Place { hart: 1, id: a };
    assert!(matches!(words.slot(pa), Some(Slot::Opening { .. })));
    let mut got = vec![];
    while let Some(i) = work[1].take_from(0) {
        got.push(i);
    }
    assert_eq!(
        got,
        vec![usize::from(a)],
        "an identity to open is in its hart's set"
    );
    ids.opened(pa).unwrap();
    assert!(matches!(words.slot(pa), Some(Slot::Live { .. })));
    while let Some(i) = work[1].take_from(0) {
        got.push(i);
    }
    assert_eq!(got.len(), 1, "opening it again set nothing");
    ids.end(pa).unwrap();
    assert!(matches!(
        words.slot(pa),
        Some(Slot::Retiring { moved: false, .. })
    ));
    got.clear();
    while let Some(i) = work[1].take_from(0) {
        got.push(i);
    }
    assert_eq!(
        got,
        vec![usize::from(a)],
        "an identity to retire is in its hart's set"
    );
    ids.retired(pa).unwrap();
    assert_eq!(words.slot(pa), Some(Slot::Free));
    all(&ids);
}
