//! FA7: undoing a transaction allocates nothing. The pool's rollback (and `end`, and `reclaim`) runs under a heap that refuses everything, and the state is
//! as it was at `begin`.

use fsfmt::device::{DevError, Device, MemDevice, BLOCK};
use fsfmt::pool::Pool;
use fsfmt::tree::Tree;
use std::sync::atomic::Ordering;

/// The disk of the fake: what it allocates is not the code under test.
struct Disk(MemDevice);

impl Device for Disk {
    fn blocks(&self) -> u64 {
        self.0.blocks()
    }
    fn read(&mut self, a: u64, b: &mut [u8; BLOCK]) -> Result<(), DevError> {
        self.0.read(a, b)
    }
    fn write(&mut self, a: u64, d: &[u8; BLOCK]) -> Result<(), DevError> {
        failalloc::EXEMPT.fetch_add(1, Ordering::Relaxed);
        let r = self.0.write(a, d);
        failalloc::EXEMPT.fetch_sub(1, Ordering::Relaxed);
        r
    }
    fn flush(&mut self) -> Result<(), DevError> {
        self.0.flush()
    }
}

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// Run `f` with every allocation refused; says how many it asked for.
fn refused<T>(f: impl FnOnce() -> T) -> (T, usize) {
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let r = f();
    let n = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    (r, n)
}

/// What the pool would hand out, and what it is holding back.
fn state(p: &Pool<Disk>) -> (Vec<u64>, usize, u64, u64, u64) {
    let mut free = p.free_list().to_vec();
    free.sort_unstable();
    (
        free,
        p.retired_blocks(),
        p.reserved(),
        p.available(),
        p.high_water(),
    )
}

fn filled() -> (Pool<Disk>, Tree) {
    let mut p = Pool::new(Disk(MemDevice::new(3000)), 7, 1).unwrap();
    let mut t = Tree::new();
    for i in 0..300u32 {
        t.insert(&mut p, &i.to_be_bytes(), &[1; 200]).unwrap();
    }
    t.commit(&mut p).unwrap();
    for i in 0..30u32 {
        t.insert(&mut p, &i.to_be_bytes(), &[2; 200]).unwrap();
    }
    (p, t)
}

#[test]
fn rollback_end_and_reclaim_allocate_nothing() {
    let (mut p, mut t) = filled();
    p.reserve_blocks(20).unwrap();
    let root = t.root();
    let before = state(&p);

    p.begin_draw(10).unwrap();
    p.begin();
    for i in 300..400u32 {
        t.insert(&mut p, &i.to_be_bytes(), &[3; 200]).unwrap();
    }
    for i in 0..200u32 {
        t.delete(&mut p, &i.to_be_bytes()).unwrap();
    }
    assert_ne!(state(&p), before, "the transaction did something");
    let ((), asked) = refused(|| p.rollback());
    assert_eq!(asked, 0, "rollback allocates nothing");
    p.end_draw();
    let after = state(&p);
    // (the bump allocator does not go back: the blocks it handed out are free ones now)
    assert_eq!(after.1, before.1, "retired");
    assert_eq!(after.2, before.2, "reserved");
    assert_eq!(after.3, before.3, "available");
    assert!(before.0.iter().all(|a| after.0.binary_search(a).is_ok()));
    assert_eq!(
        after.0.len() as u64 - before.0.len() as u64,
        after.4 - before.4
    );

    let mut t = Tree::from_root(root);
    assert_eq!(t.verify(&mut p).unwrap().entries, 300);
    p.begin();
    for i in 0..100u32 {
        t.delete(&mut p, &i.to_be_bytes()).unwrap();
    }
    let ((), asked) = refused(|| {
        p.end();
        p.reclaim();
    });
    assert_eq!(asked, 0, "end and reclaim allocate nothing");
    assert_eq!(t.verify(&mut p).unwrap().entries, 200);
}

/// A tree operation refused part way changes nothing once the transaction is rolled back, whichever allocation it was.
#[test]
fn every_refusal_inside_a_transaction_rolls_back() {
    for n in 1usize.. {
        let (mut p, mut t) = filled();
        let root = t.root();
        let before = state(&p);
        p.begin();
        failalloc::start(n);
        failalloc::arm();
        let r = (|| {
            for i in 300..306u32 {
                t.insert(&mut p, &i.to_be_bytes(), &[3; 900])?;
            }
            for i in 40..46u32 {
                t.delete(&mut p, &i.to_be_bytes())?;
            }
            Ok::<_, fsfmt::TreeError>(())
        })();
        let made = failalloc::disarm();
        failalloc::start(0);
        if made < n {
            assert!(r.is_ok());
            break;
        }
        assert_eq!(
            r,
            Err(fsfmt::TreeError::Pool(fsfmt::pool::PoolError::NoMemory)),
            "allocation {n}"
        );
        p.rollback();
        let after = state(&p);
        assert_eq!((after.1, after.3), (before.1, before.3), "allocation {n}");
        assert_eq!(Tree::from_root(root).verify(&mut p).unwrap().entries, 300);
    }
}
