//! IPK2: the writers and the reader of one socket end around an all-or-nothing (`ATOMIC`) refusal, under loom and shuttle. The end (`kcore::sockbuf::SockBuf`) is behind one mutex (the pair's
//! lock); a refused writer sleeps until the end says WRITABLE (a condvar, the port's wake), and the reader wakes everyone after each read. The end holds all but 1,000 bytes of two pages; two
//! writers send a record of 3,000 bytes each (a byte of its own) with `ATOMIC`: the room (1,000) is short of what they need, and the reader reads 100 bytes (no page given back), then a page, then
//! the rest. **Whatever the interleaving: no record is torn (each is 3,000 equal bytes, whole, after the first 7,192), no raise is lost (every writer ends: loom finds a state where every thread
//! sleeps), and no wake is spurious (a writer woken for WRITABLE whose write is refused with no other writer's record taken meanwhile: `need` stays what the refused write needed until the room
//! reaches it, not on any read).**
//!
//! Negative control (must FAIL): feature `fault-socket-need-cleared-on-read` (a read clears `need`, so the read of 100 bytes raises WRITABLE for a write the room cannot take: the
//! writer is woken, refused again: a spurious wake).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test socket_need_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_need_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::sockbuf::{Charger, Claim, Page, Payload, SockBuf, Stage, WriteCx, WriteErr, PAGE};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Condvar, Mutex,
    },
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Condvar, Mutex,
    },
    thread,
};

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

struct Free;
impl Charger for Free {
    fn charge(&mut self) -> bool {
        true
    }
    fn credit(&mut self, _: usize) {}
}

const RECORD: usize = 3000;
const PRELOAD: usize = 2 * PAGE - 1000;

struct Shared {
    end: Mutex<SockBuf>,
    /// The port's wake: the reader after each read, a writer after its write.
    cv: Condvar,
    /// Records taken, by any writer (the spurious-wake check reads it under the end's lock).
    taken: AtomicUsize,
    spurious: AtomicUsize,
}

fn write_record(b: &mut SockBuf, id: u8) -> Result<usize, WriteErr> {
    let mut pg = Page::new().unwrap();
    pg.append(&[id; RECORD]);
    let mut pages = Stage::try_with_room(2).unwrap();
    pages.push(pg);
    let mut pay = Free;
    let mut cx = WriteCx {
        atomic: true,
        short: false,
        may_grow: true,
        pay: &mut pay,
    };
    b.write(
        Payload::Pages {
            pages: &mut pages,
            len: RECORD,
            reserve: false,
            head: &[],
        },
        &mut cx,
    )
}

fn world() -> Arc<Shared> {
    let mut b = SockBuf::new().unwrap();
    b.set_capacity(2 * PAGE as u64);
    let mut pay = Free;
    for chunk in [PAGE, PRELOAD - PAGE] {
        let mut pg = Page::new().unwrap();
        pg.append(&vec![0u8; chunk]);
        let mut pages = Stage::try_with_room(2).unwrap();
        pages.push(pg);
        let mut cx = WriteCx {
            atomic: false,
            short: false,
            may_grow: true,
            pay: &mut pay,
        };
        b.write(
            Payload::Pages {
                pages: &mut pages,
                len: chunk,
                reserve: false,
                head: &[],
            },
            &mut cx,
        )
        .unwrap();
    }
    assert_eq!(
        b.room(),
        1000,
        "the end holds all but 1,000 bytes of two pages"
    );
    Arc::new(Shared {
        end: Mutex::new(b),
        cv: Condvar::new(),
        taken: AtomicUsize::new(0),
        spurious: AtomicUsize::new(0),
    })
}

fn writer(sh: Arc<Shared>, id: u8) {
    // (one take of the end's lock per attempt: the other threads run between a refusal and the wait)
    loop {
        let mut g = sh.end.lock().unwrap();
        let before = sh.taken.load(Ordering::SeqCst);
        match write_record(&mut g, id) {
            Ok(n) => {
                assert_eq!(n, RECORD, "all or nothing");
                sh.taken.fetch_add(1, Ordering::SeqCst);
                drop(g);
                sh.cv.notify_all();
                return;
            }
            Err(WriteErr::ShouldWait) => {
                // (refused: sleep until the end says WRITABLE, then try again)
                while !g.writable() {
                    g = sh.cv.wait(g).unwrap();
                }
                drop(g);
                // woken for WRITABLE: a retry that is refused with no other record taken means the wake had no room behind it
                let mut g = sh.end.lock().unwrap();
                let taken = sh.taken.load(Ordering::SeqCst);
                match write_record(&mut g, id) {
                    Ok(n) => {
                        assert_eq!(n, RECORD);
                        sh.taken.fetch_add(1, Ordering::SeqCst);
                        drop(g);
                        sh.cv.notify_all();
                        return;
                    }
                    Err(WriteErr::ShouldWait) => {
                        if taken == before {
                            sh.spurious.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The reader: 100 bytes (no page given back), a page, then the rest; every byte it reads is kept, in order.
fn reader(sh: Arc<Shared>) -> Vec<u8> {
    let mut out = Vec::new();
    let total = PRELOAD + 2 * RECORD;
    let mut step = 0usize;
    while out.len() < total {
        let max = match step {
            0 => 100,
            1 => PAGE,
            _ => 3 * PAGE,
        };
        let mut g = sh.end.lock().unwrap();
        let mut claim = Claim::new();
        match g.claim(max, &mut claim) {
            Some(n) => {
                let k = n.min(max);
                for s in claim.slices(k) {
                    out.extend_from_slice(s);
                }
                g.commit(&mut claim, k);
                step += 1;
                drop(g);
                sh.cv.notify_all();
            }
            None => {
                // (nothing readable yet: the writers' records are to come)
                let _g = sh.cv.wait(g).unwrap();
            }
        }
    }
    out
}

#[test]
fn two_atomic_writers_and_a_reader_around_a_refusal() {
    explore(|| {
        let sh = world();
        let (a, b) = (sh.clone(), sh.clone());
        let ta = thread::spawn(move || writer(a, 1));
        let tb = thread::spawn(move || writer(b, 2));
        let out = reader(sh.clone());
        ta.join().unwrap();
        tb.join().unwrap();
        assert_eq!(out.len(), PRELOAD + 2 * RECORD);
        assert!(out[..PRELOAD].iter().all(|&x| x == 0), "the preload first");
        let (r1, r2) = (&out[PRELOAD..PRELOAD + RECORD], &out[PRELOAD + RECORD..]);
        for r in [r1, r2] {
            assert!(
                r.iter().all(|&x| x == r[0]) && (r[0] == 1 || r[0] == 2),
                "a torn record"
            );
        }
        assert_ne!(r1[0], r2[0], "each writer's record, once");
        assert_eq!(
            sh.spurious.load(Ordering::SeqCst),
            0,
            "a writer was woken for WRITABLE and refused again with no other record taken: a read cleared `need` before the room reached it"
        );
    });
}
