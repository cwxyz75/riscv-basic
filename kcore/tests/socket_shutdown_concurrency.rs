//! SC3 (OD467): `socket_shutdown` with READ against a concurrent writer and reader, under shuttle, over the real `kcore::ipc` pair. The object domain (what the pair's locks cover) is one mutex
//! here: a call is one take of it, as a call is one take of the pair's locks. One thread writes a byte at a time to one end; one shuts that end's **peer** read (the end the writer writes to
//! reads what is queued and then the end of the stream; the writer's own writes fail, as after its own shutdown); one reads the end to the end of the stream.
//! **Whatever the interleaving: no write is accepted after the shutdown call returned** (the shutdown and the pair's state are one take, K1-ORDER), **every byte accepted before it is read, once and
//! in order** (the reader drains, then ends), and **the end of the stream is PEER_CLOSED, never SHOULD_WAIT, once the shutdown has returned and the queue is empty.** Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test socket_shutdown_concurrency --target-dir target/shuttle
//! Without the cfg this file is empty.
//!
//! The negative control (`fault-socket-shutdown-read-lazy`): READ returns Ok and shuts nothing, so a write after the call is accepted. Shuttle must find the violating schedule.
#![cfg(shuttle)]

use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::job::Jobs;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

struct Dom {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    jobs: Jobs,
    /// The shutdown call has returned.
    shut_done: bool,
    /// The bytes the writer's calls accepted, with whether the shutdown had returned before the call.
    accepted: Vec<(u8, bool)>,
    /// What the reader read.
    read: Vec<u8>,
}

const BYTES: u8 = 4;

fn model() {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (w, r) = ipc::socket_create(&mut reg.cx(), &mut table).unwrap();
    let d = Arc::new(Mutex::new(Dom {
        reg,
        table,
        jobs: Jobs::new(),
        shut_done: false,
        accepted: Vec::new(),
        read: Vec::new(),
    }));
    let writer = {
        let d = d.clone();
        thread::spawn(move || {
            for b in 0..BYTES {
                let mut g = d.lock().unwrap();
                let Dom {
                    reg,
                    table,
                    shut_done,
                    accepted,
                    ..
                } = &mut *g;
                match ipc::socket_write(&mut reg.cx(), table, w, &[b]) {
                    Ok(1) => accepted.push((b, *shut_done)),
                    Ok(n) => panic!("a one-byte write took {n}"),
                    Err(Status::BadState) => return,
                    Err(e) => panic!("unexpected write error {e:?}"),
                }
                drop(g);
                thread::yield_now();
            }
        })
    };
    let shutter = {
        let d = d.clone();
        thread::spawn(move || {
            thread::yield_now();
            let mut g = d.lock().unwrap();
            let Dom {
                reg,
                table,
                shut_done,
                ..
            } = &mut *g;
            ipc::socket_shutdown(&mut reg.cx(), table, r, abi::socket_shutdown_how::READ).unwrap();
            *shut_done = true;
        })
    };
    let reader = {
        let d = d.clone();
        thread::spawn(move || {
            for _ in 0..2 * BYTES {
                let mut g = d.lock().unwrap();
                let Dom {
                    reg,
                    table,
                    jobs,
                    read,
                    ..
                } = &mut *g;
                match ipc::socket_read_in(&mut reg.cx(), table, r, 8, jobs) {
                    Ok(v) => read.extend_from_slice(&v),
                    Err(Status::ShouldWait) => {}
                    Err(Status::PeerClosed) => return,
                    Err(e) => panic!("unexpected read error {e:?}"),
                }
                drop(g);
                thread::yield_now();
            }
        })
    };
    writer.join().unwrap();
    shutter.join().unwrap();
    reader.join().unwrap();
    let mut g = d.lock().unwrap();
    let Dom {
        reg,
        table,
        jobs,
        accepted,
        read,
        ..
    } = &mut *g;
    // (what the reader had not taken yet)
    loop {
        match ipc::socket_read_in(&mut reg.cx(), table, r, 8, jobs) {
            Ok(v) => read.extend_from_slice(&v),
            Err(Status::PeerClosed) => break,
            Err(e) => panic!("after the shutdown the end of the stream is PEER_CLOSED, not {e:?}"),
        }
    }
    assert!(
        accepted.iter().all(|&(_, late)| !late),
        "a write was accepted after the shutdown returned: {accepted:?}"
    );
    let got: Vec<u8> = accepted.iter().map(|&(b, _)| b).collect();
    assert_eq!(
        *read, got,
        "the reader drained exactly what was accepted, in order"
    );
    assert_eq!(
        ipc::socket_write(&mut reg.cx(), table, w, &[9]),
        Err(Status::BadState),
        "and the writer's writes now fail"
    );
    let _: Handle = w;
}

#[test]
fn a_read_shutdown_against_a_write_and_a_read() {
    let f = Arc::new(model);
    let g = f.clone();
    shuttle::check_random(move || f(), 3000);
    shuttle::check_pct(move || g(), 3000, 3);
}
