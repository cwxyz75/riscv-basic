//! Refused allocations and damaged files: an error, never a panic, an abort or a hang.
mod common;

use common::*;
use dynload::{headers, relocate, Error, LoadOrder, Module, Object, Relative, Segment};
use std::sync::atomic::Ordering::Relaxed;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn forget(e: Error<'_>) -> Error<'static> {
    match e {
        Error::NoMemory => Error::NoMemory,
        _ => Error::Malformed("not a refusal"),
    }
}

/// The test's own room, which is not the code under test.
fn room<T>() -> Vec<T> {
    failalloc::EXEMPT.fetch_add(1, Relaxed);
    let v = Vec::with_capacity(4);
    failalloc::EXEMPT.fetch_sub(1, Relaxed);
    v
}

/// Parse, order, lay out and relocate, as a loader does; `mems` are made before.
fn load(
    built: &[&Built; 4],
    mems: &mut [Memory],
    images: &[Vec<Segment<'_>>],
) -> Result<(), Error<'static>> {
    let mut objects = room();
    for (b, image) in built.iter().zip(images) {
        objects.push(Object::parse(image, b.dynamic_bytes()).map_err(forget)?);
    }
    let mut order = LoadOrder::new(objects[0].needed(), &[b"libsys.so"]).map_err(forget)?;
    let mut next = 1;
    while order.next().is_some() {
        order
            .loaded(objects[next].soname(), objects[next].needed())
            .map_err(forget)?;
        next += 1;
    }
    order.init_order().map_err(forget)?;
    let tls = dynload::static_tls(built.iter().map(|b| {
        b.tls
            .map(|t| kshared::tls::Module::new(t.vaddr, t.filesz, t.memsz, t.align).unwrap())
    }))
    .map_err(forget)?;
    let mut modules = room();
    for (i, object) in objects.into_iter().enumerate() {
        modules.push(Module {
            object,
            base: base(i),
            tls: tls.slots[i],
        });
    }
    for (i, mem) in mems.iter_mut().enumerate() {
        relocate(&modules, i, mem, Relative::Apply).map_err(forget)?;
    }
    Ok(())
}

#[test]
fn every_refused_allocation_is_no_memory() {
    let dir = Dir::new("alloc");
    let d = diamond(&dir, "gnu");
    let all = d.all();
    let images: Vec<_> = all.iter().map(|b| b.image()).collect();
    let fresh: Vec<Memory> = all.iter().map(|b| b.memory()).collect();
    // (the test's own vectors are reserved outside the count: only the crate's allocations fail)
    for n in 1..500 {
        let mut mems = fresh.clone();
        failalloc::start(n);
        failalloc::arm();
        let got = load(&all, &mut mems, &images);
        let made = failalloc::disarm();
        if made < n {
            assert_eq!(got, Ok(()));
            assert!(n > 1, "nothing allocates?");
            return;
        }
        assert_eq!(got, Err(Error::NoMemory), "allocation {n}");
    }
    panic!("500 allocations and not done");
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// Damaged bytes anywhere in the tables: whatever is answered, it ends and does not panic.
#[test]
fn damaged_images_never_panic() {
    let dir = Dir::new("fuzz");
    let mut rng = Rng(0x2027_0102);
    for hash in ["gnu", "sysv"] {
        let d = diamond(&dir, hash);
        let good = modules(&d.all());
        for victim in [&d.exe, &d.a] {
            for _ in 0..4000 {
                let mut bad = victim.clone();
                for _ in 0..1 + rng.next(4) {
                    // (half the damage in the dynamic section, where the pointers and sizes are)
                    let at = if rng.next(2) == 0 {
                        (bad.dynamic.offset as usize) + rng.next(bad.dynamic.filesz as usize)
                    } else {
                        rng.next(bad.loads[0].filesz as usize)
                    };
                    bad.bytes[at] = match rng.next(4) {
                        0 => 0xff,
                        1 => 0,
                        2 => bad.bytes[at].wrapping_add(1),
                        _ => rng.next(256) as u8,
                    };
                }
                let image = bad.image();
                let Ok(object) = Object::parse(&image, bad.dynamic_bytes()) else {
                    continue;
                };
                // (the order over whatever names it now has: each round loads one, and there are only so many names)
                if let Ok(mut order) = LoadOrder::new(object.needed(), &[]) {
                    for _ in 0..32 {
                        if order.next().is_none() {
                            let _ = order.init_order();
                            break;
                        }
                        if order.loaded(object.soname(), object.needed()).is_err() {
                            break;
                        }
                    }
                }
                for i in 0..40 {
                    let _ = object.symbol(i);
                }
                let _ = object.lookup(b"afun", Some(b"LIBOS_1"));
                let _ = object.lookup(b"nothing_here", None);
                let m = [Module {
                    object,
                    base: base(0),
                    tls: good[0].tls,
                }];
                let mut mem = bad.memory();
                let _ = relocate(&m, 0, &mut mem, Relative::Apply);
            }
        }
    }
    for _ in 0..4000 {
        let mut p = vec![0u8; 56 * (1 + rng.next(3))];
        for b in p.iter_mut() {
            *b = if rng.next(3) == 0 {
                rng.next(256) as u8
            } else {
                0
            };
        }
        p[0] = [1, 2, 7][rng.next(3)];
        let _ = headers(&p);
    }
}

/// A refused `loaded` changes nothing: the same call again goes on as if the first had not been made.
#[test]
fn a_refused_step_of_the_load_order_changes_nothing() {
    let (a, b): (&[u8], &[u8]) = (b"a", b"b");
    for n in 1..20 {
        let mut order = LoadOrder::new(&[a], &[]).unwrap();
        failalloc::start(n);
        failalloc::arm();
        let got = order.loaded(Some(a), &[b]);
        if failalloc::disarm() < n {
            assert!(n > 1, "nothing allocates?");
            return;
        }
        assert_eq!(got, Err(Error::NoMemory));
        assert_eq!(order.next(), Some(a), "allocation {n}");
        assert_eq!(order.loaded(Some(a), &[b]), Ok(dynload::Loaded::New));
        assert_eq!(order.next(), Some(b));
        assert_eq!(order.loaded(None, &[]), Ok(dynload::Loaded::New));
        assert_eq!(*order.init_order().unwrap(), [2, 1, 0]);
    }
    panic!("20 allocations and not done");
}
