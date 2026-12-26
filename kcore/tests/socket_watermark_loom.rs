//! T410: a reader that sets its low-water mark while writers send, under loom and shuttle. The end (`kcore::sockbuf::SockBuf`) is behind one mutex (the pair's lock); a reader that has no
//! READABLE sleeps on a condvar (the port's wake) and every writer's write and the writer's shutdown wake it, as the settle of the pair does. Three writers send 100 bytes each; the
//! reader sets its mark to 300 (in a take of its own, racing the writes) and waits until `readable_with` says so. A second run: one writer sends 100 bytes and ends the stream, and the
//! reader's mark is 1,000. **Whatever the interleaving: the reader is always told (no thread is left asleep: loom finds a state where every thread sleeps), only when 300 bytes are queued
//! (never a spurious wake below the mark with the stream still open), and in the second run when the stream has ended with the 100 bytes queued.**
//!
//! Negative control (must FAIL): feature `fault-socket-watermark-strict` (READABLE needs the queue *past* the mark: with exactly 300 bytes sent the reader sleeps for ever).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test socket_watermark_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_watermark_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::sockbuf::{Charger, Page, Payload, SockBuf, Stage, WriteCx};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Condvar, Mutex},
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

/// The end, and whether its writer has shut its write side.
struct End {
    buf: SockBuf,
    ended: bool,
}

fn world() -> Arc<(Mutex<End>, Condvar)> {
    Arc::new((
        Mutex::new(End {
            buf: SockBuf::new().unwrap(),
            ended: false,
        }),
        Condvar::new(),
    ))
}

fn send(w: &Arc<(Mutex<End>, Condvar)>, n: usize, then_end: bool) {
    let mut g = w.0.lock().unwrap();
    let mut pg = Page::new().unwrap();
    pg.append(&vec![7u8; n]);
    let mut pages = Stage::try_with_room(2).unwrap();
    pages.push(pg);
    let mut pay = Free;
    let mut cx = WriteCx {
        atomic: false,
        short: false,
        may_grow: true,
        pay: &mut pay,
    };
    g.buf
        .write(
            Payload::Pages {
                pages: &mut pages,
                len: n,
                reserve: false,
                head: &[],
            },
            &mut cx,
        )
        .unwrap();
    g.ended |= then_end;
    // (the settle of the pair: the reader is told in the same take)
    w.1.notify_all();
}

/// The reader: sets the mark (a take of its own), then waits for READABLE as an `object_wait` does: look, sleep, look again. Returns what was queued and whether the stream had ended.
fn read_when_told(w: &Arc<(Mutex<End>, Condvar)>, mark: usize) -> (usize, bool) {
    {
        let mut g = w.0.lock().unwrap();
        g.buf.set_watermark(mark);
        w.1.notify_all();
    }
    let mut g = w.0.lock().unwrap();
    loop {
        let ended = g.ended;
        if g.buf.readable_with(ended) {
            return (g.buf.queued(), ended);
        }
        g = w.1.wait(g).unwrap();
    }
}

#[test]
fn a_reader_is_told_when_the_mark_is_reached_and_not_before() {
    explore(|| {
        let w = world();
        let writers: Vec<_> = (0..3)
            .map(|_| {
                let w = w.clone();
                thread::spawn(move || send(&w, 100, false))
            })
            .collect();
        let (queued, _) = read_when_told(&w, 300);
        assert!(
            queued >= 300,
            "told with {queued} of 300 queued and the stream open"
        );
        for t in writers {
            t.join().unwrap();
        }
    });
}

#[test]
fn a_reader_is_told_of_the_end_of_a_stream_that_stops_short_of_the_mark() {
    explore(|| {
        let w = world();
        let writer = {
            let w = w.clone();
            thread::spawn(move || send(&w, 100, true))
        };
        let (queued, ended) = read_when_told(&w, 1000);
        assert!(
            ended && queued == 100,
            "told with {queued} queued, ended {ended}"
        );
        writer.join().unwrap();
    });
}
