//! T410 and T406 (OD457): a socket end's low-water mark (`socket_set_watermark`, `SO_RCVLOWAT`) and a writer's sizing of the peer's queue
//! (`socket_set_capacity` with `PEER`), against a reference.
//!
//! * **READABLE follows the mark.** Random writes, reads, marks, shutdowns and closes on both ends of a pair; after every step each open end's READABLE is exactly
//!   `queued > 0 && (queued >= mark || the peer shut or closed)` (the queue is far from full, so the "writer is stuck" arm is its own test), and `socket_read`
//!   takes what is there whatever the mark (its own rule is unchanged).
//! * **A stuck writer ends the wait.** A mark above what the queue can hold, or a queue of one-byte pages that is full, raises READABLE (else a reader waiting for the
//!   mark and a writer waiting for room would wait for each other).
//! * **The peer's capacity.** A writer's `PEER` call sets the queue its writes fill: needs WRITE (not READ), refuses an unknown flag, less than a page and more than
//!   `SOCKET_PEER_CAPACITY_MAX`, answers PEER_CLOSED with no peer, and changes the writer's WRITABLE in the same step.
//!
//! Mutation checks (by hand, once each): `readable_with` ignoring the mark fails `readable_follows_the_mark`; dropping `|| !self.writable()` from it fails
//! `a_mark_above_the_capacity_does_not_strand_the_reader`; the `PEER` arm of `socket_set_capacity_in` resolving READ instead of WRITE fails
//! `a_writer_sizes_the_peers_queue_and_a_reader_cannot`.
mod common;
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::job::Jobs;

struct World {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    h: [Handle; 2],
    jobs: Jobs,
}

impl World {
    fn new() -> World {
        let mut reg = kcore::ipc::KOwned::new();
        reg.cx().obs_enable().unwrap();
        let mut t = HandleTable::new(64);
        let h = ipc::socket_create(&mut reg.cx(), &mut t).unwrap();
        World {
            reg,
            t,
            h: [h.0, h.1],
            jobs: Jobs::new(),
        }
    }
    fn word(&self, e: usize) -> u32 {
        ipc::signals_of(&self.reg.reg, &self.t, self.h[e]).unwrap()
    }
    fn write(&mut self, e: usize, n: usize) -> Result<usize, Status> {
        ipc::socket_write_in(
            &mut self.reg.cx(),
            &self.t,
            self.h[e],
            &vec![9u8; n],
            0,
            &mut self.jobs,
        )
    }
    fn read(&mut self, e: usize, n: usize) -> Result<Vec<u8>, Status> {
        ipc::socket_read_in(&mut self.reg.cx(), &self.t, self.h[e], n, &mut self.jobs)
    }
    fn mark(&mut self, e: usize, n: u64) -> Result<(), Status> {
        ipc::socket_set_watermark(&mut self.reg.cx(), &self.t, self.h[e], n)
    }
    fn cap(&mut self, e: usize, n: u64, flags: u64) -> Result<(), Status> {
        ipc::socket_set_capacity(&mut self.reg.cx(), &self.t, self.h[e], n, flags)
    }
}

const READABLE: u32 = signals::READABLE;

#[test]
fn readable_follows_the_mark() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1);
        let mut w = World::new();
        // the reference: bytes queued for each end's reader, its mark, who shut or closed
        let mut queued = [0usize; 2];
        let mut mark = [1usize; 2];
        let mut shut = [false; 2];
        let mut closed = [false; 2];
        for step in 0..STEPS {
            let e = (rng.next() % 2) as usize;
            let o = 1 - e;
            let what = format!("seed {seed} step {step}");
            match rng.next() % 8 {
                0..=2 if !closed[e] && !closed[o] && !shut[e] && queued[o] < 6000 => {
                    let n = 1 + (rng.next() % 200) as usize;
                    assert_eq!(w.write(e, n), Ok(n), "{what}: a write");
                    queued[o] += n;
                }
                3 | 4 if !closed[e] => {
                    let n = 1 + (rng.next() % 300) as usize;
                    match w.read(e, n) {
                        // (a read takes what is there, whatever the mark)
                        Ok(got) => {
                            assert_eq!(got.len(), n.min(queued[e]), "{what}: a read's count");
                            queued[e] -= got.len();
                        }
                        Err(s) => {
                            assert_eq!(queued[e], 0, "{what}: refused with bytes queued: {s:?}");
                        }
                    }
                }
                5 if !closed[e] => {
                    let m = [1u64, 2, 10, 100, 1000, 5000, 100_000][(rng.next() % 7) as usize];
                    w.mark(e, m).unwrap();
                    mark[e] = m as usize;
                }
                6 if !closed[e] => {
                    // (SC3: WRITE shuts this end's write side, READ the peer's, BOTH both; a READ with the peer closed changes nothing)
                    let how = [
                        abi::socket_shutdown_how::WRITE,
                        abi::socket_shutdown_how::READ,
                        abi::socket_shutdown_how::BOTH,
                    ][(rng.next() % 3) as usize];
                    ipc::socket_shutdown(&mut w.reg.cx(), &w.t, w.h[e], how).unwrap();
                    if how & abi::socket_shutdown_how::WRITE != 0 {
                        shut[e] = true;
                    }
                    if how & abi::socket_shutdown_how::READ != 0 && !closed[o] {
                        shut[o] = true;
                    }
                }
                7 if !closed[e] && rng.next().is_multiple_of(6) => {
                    w.t.close(&mut w.reg.cx(), w.h[e]).unwrap();
                    closed[e] = true;
                }
                _ => {}
            }
            for e in 0..2 {
                if closed[e] {
                    continue;
                }
                let ended = closed[1 - e] || shut[1 - e];
                // (SC3: the shut halves are in the word whichever call made them: this end's own write side (WRITE_SHUT, no WRITABLE) and, with the peer open, the peer's (WRITE_CLOSED))
                let word = w.word(e);
                assert_eq!(
                    word & signals::WRITE_SHUT != 0,
                    shut[e],
                    "seed {seed} step {step}: end {e}: WRITE_SHUT"
                );
                assert!(
                    !shut[e] || word & signals::WRITABLE == 0,
                    "seed {seed} step {step}: end {e}: a shut end is writable"
                );
                if !closed[1 - e] {
                    assert_eq!(
                        word & signals::WRITE_CLOSED != 0,
                        shut[1 - e],
                        "seed {seed} step {step}: end {e}: WRITE_CLOSED"
                    );
                }
                let want = queued[e] > 0 && (queued[e] >= mark[e] || ended);
                assert_eq!(
                    w.word(e) & READABLE != 0,
                    want,
                    "seed {seed} step {step}: end {e}: queued {} mark {} ended {ended}",
                    queued[e],
                    mark[e]
                );
            }
        }
    }
}

#[test]
fn the_mark_is_checked_and_reported() {
    let mut w = World::new();
    assert_eq!(w.mark(0, 0), Err(Status::InvalidArgs), "a mark of 0");
    assert_eq!(
        ipc::socket_set_watermark(&mut w.reg.cx(), &w.t, Handle(0x777), 4),
        Err(Status::BadHandle)
    );
    let ev = ipc::event_create(&mut w.reg.cx(), &mut w.t).unwrap();
    assert_eq!(
        ipc::socket_set_watermark(&mut w.reg.cx(), &w.t, ev, 4),
        Err(Status::WrongType)
    );
    // a handle with no READ may not set the reader's mark
    let wo =
        w.t.duplicate(&mut w.reg.cx(), w.h[1], Rights::WRITE)
            .unwrap();
    assert_eq!(
        ipc::socket_set_watermark(&mut w.reg.cx(), &w.t, wo, 4),
        Err(Status::AccessDenied)
    );
    w.mark(1, 4).unwrap();
    let info = ipc::socket_info(&w.reg.reg, w.reg.reg.live_ids()[0]);
    assert!(info.is_some());
    let marks: Vec<u64> = w
        .reg
        .reg
        .live_ids()
        .iter()
        .filter_map(|&id| ipc::socket_info(&w.reg.reg, id))
        .map(|i| i.watermark)
        .collect();
    assert!(marks.contains(&4) && marks.contains(&1), "{marks:?}");
}

#[test]
fn the_mark_is_met_by_writes_and_lost_by_reads() {
    let mut w = World::new();
    w.mark(1, 100).unwrap();
    w.write(0, 60).unwrap();
    assert_eq!(w.word(1) & READABLE, 0, "60 of 100");
    w.write(0, 40).unwrap();
    assert_ne!(w.word(1) & READABLE, 0, "100 of 100");
    // lowering the mark to what is queued raises READABLE in the same step, and raising it lowers it
    w.mark(1, 101).unwrap();
    assert_eq!(w.word(1) & READABLE, 0);
    w.mark(1, 100).unwrap();
    assert_ne!(w.word(1) & READABLE, 0);
    // a read of part of it: what is left is below the mark, READABLE is down, and a read still takes it
    assert_eq!(w.read(1, 30).unwrap().len(), 30);
    assert_eq!(w.word(1) & READABLE, 0, "70 of 100");
    assert_eq!(
        w.read(1, 100).unwrap().len(),
        70,
        "a read takes what is there"
    );
    // the peer's end of the stream: what is queued is all there will be
    w.write(0, 5).unwrap();
    assert_eq!(w.word(1) & READABLE, 0);
    ipc::socket_shutdown(
        &mut w.reg.cx(),
        &w.t,
        w.h[0],
        abi::socket_shutdown_how::WRITE,
    )
    .unwrap();
    assert_ne!(
        w.word(1) & READABLE,
        0,
        "the writer shut: 5 bytes are all there will be"
    );
}

#[test]
fn a_mark_above_the_capacity_does_not_strand_the_reader() {
    let mut w = World::new();
    w.cap(1, 8192, 0).unwrap();
    w.mark(1, 100_000).unwrap();
    // a writer fills what the queue can take, and is then stuck: the reader must be told
    let mut sent = 0;
    loop {
        match w.write(0, 1000) {
            Ok(n) => sent += n,
            Err(Status::ShouldWait) => break,
            Err(e) => panic!("{e:?}"),
        }
        assert!(sent < 1 << 20);
        if sent <= 4096 {
            assert_eq!(w.word(1) & READABLE, 0, "{sent} of 100000, with room left");
        }
    }
    assert_eq!(w.word(0) & signals::WRITABLE, 0);
    assert_ne!(
        w.word(1) & READABLE,
        0,
        "the writer waits for room and the reader for the mark: READABLE breaks the tie"
    );
    // a read that frees no page makes no room: the writer is still stuck, and so READABLE stays
    assert_eq!(w.read(1, 100).unwrap().len(), 100);
    assert_ne!(w.word(1) & READABLE, 0, "no page was freed");
    // a read that frees one makes room: the writer is writable again and the reader, below the mark and not stuck, waits again
    assert!(!w.read(1, 4096).unwrap().is_empty());
    assert_eq!(w.word(1) & READABLE, 0, "room again, below the mark");
    assert_ne!(w.word(0) & signals::WRITABLE, 0);
}

#[test]
fn a_writer_sizes_the_peers_queue_and_a_reader_cannot() {
    use abi::socket_capacity_flags::PEER;
    let mut w = World::new();
    // the writer is end 0: a handle with WRITE only, as a pipe's write end is
    let wo =
        w.t.duplicate(&mut w.reg.cx(), w.h[0], Rights::WRITE)
            .unwrap();
    let ro =
        w.t.duplicate(&mut w.reg.cx(), w.h[0], Rights::READ)
            .unwrap();
    let set = |w: &mut World, h: Handle, n: u64, f: u64| {
        ipc::socket_set_capacity(&mut w.reg.cx(), &w.t, h, n, f)
    };
    assert_eq!(
        set(&mut w, wo, 8192, PEER),
        Ok(()),
        "a writer sizes the peer"
    );
    assert_eq!(
        set(&mut w, ro, 8192, PEER),
        Err(Status::AccessDenied),
        "READ is not the right to size the peer's queue"
    );
    assert_eq!(
        set(&mut w, wo, 8192, 0),
        Err(Status::AccessDenied),
        "and WRITE is not the right to size one's own"
    );
    assert_eq!(
        set(&mut w, wo, 8192, PEER | 2),
        Err(Status::InvalidArgs),
        "an unknown flag"
    );
    assert_eq!(
        set(&mut w, wo, 4095, PEER),
        Err(Status::InvalidArgs),
        "below a page"
    );
    assert_eq!(
        set(&mut w, wo, abi::limits::SOCKET_PEER_CAPACITY_MAX + 1, PEER),
        Err(Status::InvalidArgs),
        "past the most a writer may ask for"
    );
    assert_eq!(
        set(&mut w, wo, abi::limits::SOCKET_PEER_CAPACITY_MAX, PEER),
        Ok(())
    );
    // the reader's own end keeps no maximum
    let own = w.h[1];
    assert_eq!(set(&mut w, own, 8 << 20, 0), Ok(()));
    // the queue the writer's writes fill is what was set: 8 KiB takes 8 KiB and refuses a byte more, and the writer's WRITABLE follows in the same step
    set(&mut w, wo, 8192, PEER).unwrap();
    let mut sent = 0;
    while let Ok(n) = w.write(0, 1024) {
        sent += n;
        assert!(sent <= 1 << 20);
    }
    assert_eq!(sent, 8192, "the peer's capacity, not the writer's own");
    assert_eq!(w.word(0) & signals::WRITABLE, 0);
    set(&mut w, wo, 16384, PEER).unwrap();
    assert_ne!(
        w.word(0) & signals::WRITABLE,
        0,
        "a larger queue raises WRITABLE at once"
    );
    // with the peer gone there is nothing to size
    w.t.close(&mut w.reg.cx(), w.h[1]).unwrap();
    assert_eq!(set(&mut w, wo, 8192, PEER), Err(Status::PeerClosed));
}
