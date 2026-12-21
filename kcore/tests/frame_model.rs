//! The frame database against a trivially simple reference model: a map from
//! frame number to reference count, and the set of free frames.
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::frame::{FrameDb, FrameError};
use std::collections::BTreeMap;

#[test]
fn random_operations_agree_with_the_model() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let (base, count) = (100 + rng.below(50), 1 + rng.below(40) as usize);
        let mut db = FrameDb::new(base, count);
        let mut model: BTreeMap<u64, u32> = BTreeMap::new(); // allocated frames and their counts
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(5) {
                0 | 1 => match db.alloc() {
                    Some(pfn) => {
                        assert!(
                            (base..base + count as u64).contains(&pfn),
                            "{ctx}: alloc outside range"
                        );
                        assert!(
                            model.insert(pfn, 1).is_none(),
                            "{ctx}: alloc returned a frame in use"
                        );
                    }
                    None => assert_eq!(model.len(), count, "{ctx}: alloc failed with frames free"),
                },
                2 => {
                    let pfn = base + rng.below(count as u64 + 4) - 2;
                    let result = db.inc(pfn);
                    match model.get_mut(&pfn) {
                        Some(n) => {
                            assert_eq!(result, Ok(()), "{ctx}");
                            *n += 1;
                        }
                        None if (base..base + count as u64).contains(&pfn) => {
                            assert_eq!(result, Err(FrameError::NotAllocated), "{ctx}")
                        }
                        None => assert_eq!(result, Err(FrameError::NotManaged), "{ctx}"),
                    }
                }
                _ => {
                    let pfn = base + rng.below(count as u64 + 4) - 2;
                    let result = db.dec(pfn);
                    match model.get_mut(&pfn) {
                        Some(n) => {
                            *n -= 1;
                            assert_eq!(result, Ok(*n == 0), "{ctx}: dec result");
                            if *n == 0 {
                                model.remove(&pfn);
                            }
                        }
                        None if (base..base + count as u64).contains(&pfn) => {
                            assert_eq!(result, Err(FrameError::NotAllocated), "{ctx}")
                        }
                        None => assert_eq!(result, Err(FrameError::NotManaged), "{ctx}"),
                    }
                }
            }
            assert_eq!(db.free_count(), count - model.len(), "{ctx}: free count");
            for (&pfn, &n) in &model {
                assert_eq!(db.refs(pfn), Some(n), "{ctx}: refs of {pfn}");
            }
            db.audit().unwrap_or_else(|e| panic!("{ctx}: audit: {e}"));
        }
        // Give everything back: the baseline is restored.
        for (pfn, n) in model {
            for _ in 0..n {
                db.dec(pfn).unwrap();
            }
        }
        assert_eq!(db.free_count(), count, "seed {seed}: not back to baseline");
    }
}

#[test]
fn exhaustion_and_reuse() {
    let mut db = FrameDb::new(0, 3);
    let a = db.alloc().unwrap();
    let b = db.alloc().unwrap();
    let c = db.alloc().unwrap();
    assert_eq!(db.alloc(), None);
    assert_eq!(db.dec(b), Ok(true));
    assert_eq!(db.alloc(), Some(b), "a freed frame is handed out again");
    assert_eq!(db.dec(b), Ok(true));
    assert_eq!(
        db.dec(b),
        Err(FrameError::NotAllocated),
        "double free is an error, not a panic"
    );
    let _ = (a, c);
}

#[test]
fn zero_frames_is_fine() {
    let mut db = FrameDb::new(10, 0);
    assert_eq!(db.alloc(), None);
    assert_eq!(db.free_count(), 0);
    db.audit().unwrap();
}

// ---- T323: pins -------------------------------------------------------------------------------------------------------------------
//
// A pin is a count in the frame's record, beside its reference count, that says "do not take this frame away from its holders now": reclaim
// skips a pinned frame, the write-out path pins the page it is writing, and a device mapping pins the frames it names. **A pin holds a
// reference** (`pin` adds one, `unpin` drops it and frees the frame if it was the last), so whatever the frame's other holders do, a pinned
// frame is never freed; and a holder that drops a reference a pin holds (one more than it had) is refused, `FrameError::Pinned`, with nothing
// changed. Pins balance (`unpin` of an unpinned frame is `NotPinned`); the audit holds `pins <= refs`.

#[test]
fn a_pinned_frame_is_never_freed() {
    let mut db = FrameDb::new(10, 4);
    let a = db.alloc().unwrap();
    assert_eq!(db.pins(a), Some(0));
    assert!(!db.is_pinned(a));
    let free = db.free_count();
    db.pin(a).unwrap();
    db.pin(a).unwrap();
    assert!(db.is_pinned(a));
    assert_eq!((db.refs(a), db.pins(a)), (Some(3), Some(2)));
    // the frame's holder lets go (its VMO is shrunk, or goes): the frame stays, held by the pins
    assert_eq!(db.dec(a), Ok(false));
    assert_eq!((db.refs(a), db.pins(a)), (Some(2), Some(2)));
    assert_eq!(
        db.free_count(),
        free,
        "a pinned frame is not on the free lists"
    );
    db.audit().unwrap();
    // one drop too many (a holder that had none left) would take a pin's reference: refused, nothing changed
    assert_eq!(db.dec(a), Err(FrameError::Pinned));
    assert_eq!((db.refs(a), db.pins(a)), (Some(2), Some(2)));
    db.audit().unwrap();
    // a new holder comes and goes meanwhile
    db.inc(a).unwrap();
    assert_eq!(db.dec(a), Ok(false));
    // pins balance: the frame is freed by the last unpin, and not before
    assert_eq!(db.unpin(a), Ok(false));
    assert!(db.is_pinned(a));
    assert_eq!(db.unpin(a), Ok(true));
    assert_eq!(db.free_count(), free + 1);
    assert_eq!(db.unpin(a), Err(FrameError::NotPinned));
    db.audit().unwrap();
}

#[test]
fn an_unpin_that_leaves_other_holders_does_not_free() {
    let mut db = FrameDb::new(0, 2);
    let a = db.alloc().unwrap();
    db.pin(a).unwrap();
    assert_eq!(db.unpin(a), Ok(false), "the VMO still holds it");
    assert_eq!(db.refs(a), Some(1));
    assert!(!db.is_pinned(a));
    assert_eq!(db.unpin(a), Err(FrameError::NotPinned));
    assert_eq!(db.dec(a), Ok(true));
}

#[test]
fn a_pin_needs_an_allocated_managed_frame() {
    let mut db = FrameDb::new(10, 2);
    let a = db.alloc().unwrap();
    assert_eq!(db.dec(a), Ok(true));
    assert_eq!(db.pin(a), Err(FrameError::NotAllocated));
    assert_eq!(db.pin(5), Err(FrameError::NotManaged));
    assert_eq!(db.unpin(5), Err(FrameError::NotManaged));
    assert_eq!(db.unpin(a), Err(FrameError::NotPinned));
    assert_eq!(db.pins(5), None);
    assert!(!db.is_pinned(5));
    assert_eq!(db.free_count(), 2, "a refused pin changed nothing");
}

#[test]
fn a_freed_frame_comes_back_unpinned() {
    let mut db = FrameDb::new(0, 1);
    let a = db.alloc().unwrap();
    db.pin(a).unwrap();
    assert_eq!(db.dec(a), Ok(false));
    assert_eq!(db.unpin(a), Ok(true));
    let b = db.alloc().unwrap();
    assert_eq!(b, a);
    assert_eq!(
        (db.pins(b), db.refs(b)),
        (Some(0), Some(1)),
        "the new holder inherits no pin"
    );
    assert_eq!(db.dec(b), Ok(true));
}

#[test]
fn random_pins_agree_with_the_model() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed ^ 0x7155);
        let (base, count) = (100 + rng.below(50), 1 + rng.below(30) as usize);
        let mut db = FrameDb::new(base, count);
        let mut model: BTreeMap<u64, (u32, u32)> = BTreeMap::new(); // refs (pins included), pins
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let pfn = base + rng.below(count as u64 + 2);
            let managed = (base..base + count as u64).contains(&pfn);
            match rng.below(7) {
                0 | 1 => {
                    if let Some(p) = db.alloc() {
                        assert!(model.insert(p, (1, 0)).is_none(), "{ctx}");
                    }
                }
                2 => {
                    let r = db.inc(pfn);
                    if let Some((n, _)) = model.get_mut(&pfn) {
                        assert_eq!(r, Ok(()), "{ctx}");
                        *n += 1;
                    } else {
                        assert!(r.is_err(), "{ctx}");
                    }
                }
                3 | 4 => {
                    let r = db.pin(pfn);
                    match model.get_mut(&pfn) {
                        Some((n, p)) => {
                            assert_eq!(r, Ok(()), "{ctx}");
                            *n += 1;
                            *p += 1;
                        }
                        None if managed => assert_eq!(r, Err(FrameError::NotAllocated), "{ctx}"),
                        None => assert_eq!(r, Err(FrameError::NotManaged), "{ctx}"),
                    }
                }
                5 => {
                    let r = db.unpin(pfn);
                    match model.get_mut(&pfn) {
                        Some((n, p)) if *p > 0 => {
                            *n -= 1;
                            *p -= 1;
                            assert_eq!(r, Ok(*n == 0), "{ctx}");
                            if *n == 0 {
                                model.remove(&pfn);
                            }
                        }
                        Some(_) => assert_eq!(r, Err(FrameError::NotPinned), "{ctx}"),
                        None if managed => assert_eq!(r, Err(FrameError::NotPinned), "{ctx}"),
                        None => assert_eq!(r, Err(FrameError::NotManaged), "{ctx}"),
                    }
                }
                _ => {
                    let r = db.dec(pfn);
                    match model.get_mut(&pfn) {
                        Some((n, p)) if *p >= *n => {
                            assert_eq!(r, Err(FrameError::Pinned), "{ctx}: took a pin's reference")
                        }
                        Some((n, _)) => {
                            *n -= 1;
                            assert_eq!(r, Ok(*n == 0), "{ctx}");
                            if *n == 0 {
                                model.remove(&pfn);
                            }
                        }
                        None if managed => assert_eq!(r, Err(FrameError::NotAllocated), "{ctx}"),
                        None => assert_eq!(r, Err(FrameError::NotManaged), "{ctx}"),
                    }
                }
            }
            assert_eq!(db.free_count(), count - model.len(), "{ctx}: free count");
            for (&p, &(n, k)) in &model {
                assert_eq!(db.refs(p), Some(n), "{ctx}: refs of {p}");
                assert_eq!(db.pins(p), Some(k), "{ctx}: pins of {p}");
                assert_eq!(db.is_pinned(p), k > 0, "{ctx}");
                assert!(k <= n, "{ctx}: the model's own rule");
            }
            db.audit().unwrap_or_else(|e| panic!("{ctx}: audit: {e}"));
        }
        // the holders let go, then the pins are dropped: every frame is given back at its last pin
        for (&pfn, &(n, k)) in &model {
            for i in 0..n - k {
                assert_eq!(db.dec(pfn), Ok(k == 0 && i + 1 == n - k), "seed {seed}");
            }
            for i in 0..k {
                assert_eq!(db.unpin(pfn), Ok(i + 1 == k), "seed {seed}");
            }
        }
        assert_eq!(db.free_count(), count, "seed {seed}: not back to baseline");
        db.audit().unwrap();
    }
}

/// STR16: a frame number must leave the page map's mark bits free: a machine with frames at or above 2^44 is refused.
#[test]
fn frame_numbers_must_be_below_two_to_the_forty_four() {
    assert!(FrameDb::pfns_fit(&[(0x8_0000, 1 << 20)]));
    assert!(FrameDb::pfns_fit(&[((1 << 44) - 10, 10)]));
    assert!(!FrameDb::pfns_fit(&[((1 << 44) - 10, 11)]));
    assert!(!FrameDb::pfns_fit(&[(0x8_0000, 16), (1 << 44, 1)]));
}
