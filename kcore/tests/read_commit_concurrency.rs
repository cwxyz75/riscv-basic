//! Take, copy, commit (OD161, T285; OSP4 part 3: a channel read holds its message, `hot::HeldRead`) under shuttle, over the real `kcore::ipc`
//! queue: two readers of one endpoint that take (a channel) or claim (a stream) under the object lock, copy with it let go (a yield point, where
//! the copy may fail), and commit under it again, against a writer (the channel's last message, the stream's second half), a killer that
//! closes the readers' handle (what a process teardown does to the table) and a peer that closes. Whatever the interleaving: every message
//! is delivered exactly once (two readers of one end may commit a held message after the one behind it: SYSCALLS, "Two readers of one end") and
//! every stream byte exactly once in the stream's order, a failed copy loses nothing, the bytes a reader copied are the
//! bytes its commit removed, and when everything is closed nothing is left alive (H4, H7). A channel read that fails its copy puts the message back
//! (`channel_abort`). Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test read_commit_concurrency --target-dir target/shuttle
//! Without the cfg this file is empty.
//!
//! The negative controls are the protocol as it was before OD161 (take at the claim, then copy: a failed copy loses the message) and a
//! stream read whose failed copy commits what it took instead of aborting (the bytes are lost); shuttle must find a violating schedule for each. (A txid read claims by the same serial; it is covered on the host,
//! `ksys/tests/read_commit.rs`, and the write of the handle numbers failing, which runs inside one lock section, there too.)
#![cfg(shuttle)]

use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::job::Jobs;
use kcore::job::JobsAt;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

/// The object domain: everything the object lock covers, with what the readers delivered, in commit order.
struct Dom {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    jobs: Jobs,
    /// (message id or first stream byte, the bytes the reader copied)
    delivered: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    /// OD161: take (a channel: the message held) or claim (a stream), copy, commit what was taken or claimed.
    PeekCopyCommit,
    /// Before OD161: take the message at the claim, then copy (a failed copy loses it).
    TakeThenCopy,
    /// Stream only: a read whose copy failed commits what it took instead of putting it back (the bytes are lost).
    CommitAfterFailedCopy,
}

/// A reader's loop: up to `msgs + 2` reads, the first copy failing when `fail_first` (a sibling unmapped the buffer).
fn channel_reader(d: Arc<Mutex<Dom>>, y: Handle, fail_first: bool, p: Protocol, msgs: u8) {
    let mut fail = fail_first;
    for _ in 0..msgs + 2 {
        let (held, bytes) = {
            let mut g = d.lock().unwrap();
            let Dom {
                reg, table, jobs, ..
            } = &mut *g;
            match p {
                Protocol::TakeThenCopy => {
                    match ipc::channel_read_in(&mut reg.cx(), table, y, 64, 4, jobs) {
                        Ok(r) => (None, r.data),
                        Err(_) => return,
                    }
                }
                _ => match ipc::channel_take(&mut reg.cx(), table, y, None, 64, 4) {
                    Ok(h) => {
                        let b = h.data().to_vec();
                        (Some(h), b)
                    }
                    Err(_) => return,
                },
            }
        };
        // the copy, with the object lock let go
        thread::yield_now();
        let mut g = d.lock().unwrap();
        let Dom {
            reg,
            table,
            jobs,
            delivered,
        } = &mut *g;
        if std::mem::take(&mut fail) {
            // (the copy failed: the call reports its status, the held message goes back; the caller reads again)
            if let Some(h) = held {
                ipc::channel_abort(&mut reg.cx(), h);
            }
            continue;
        }
        let Some(h) = held else {
            delivered.push(bytes);
            continue;
        };
        let jobs: &mut dyn JobsAt = jobs;
        match ipc::channel_finish_with(&mut reg.cx(), table, h, jobs, |_, _| Ok(()), ipc::as_ledger)
        {
            Ok(r) => {
                assert_eq!(
                    r.data, bytes,
                    "the commit took the message the reader copied"
                );
                delivered.push(bytes);
            }
            Err(Status::BadHandle) => return,
            Err(e) => panic!("unexpected commit error {e:?}"),
        }
    }
}

/// `msgs` messages, two readers (the first copy of the first failing), the killer, and the peer's close when `closer`.
fn channel_model(p: Protocol, msgs: u8, closer: bool) {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg.cx(), &mut table).unwrap();
    // the readers' own handle, which the killer closes; `keep` drains what is left at the end
    let ry = table
        .duplicate(&mut reg.cx(), y, abi::rights::Rights::CHANNEL)
        .unwrap();
    // (all but the last now; the writer thread sends the last while the readers run)
    for id in 0..msgs - 1 {
        let e = ipc::event_create(&mut reg.cx(), &mut table).unwrap();
        ipc::channel_write(&mut reg.cx(), &mut table, x, &[id; 8], &[e]).unwrap();
    }
    let d = Arc::new(Mutex::new(Dom {
        reg,
        table,
        jobs: Jobs::new(),
        delivered: Vec::new(),
    }));
    let readers: Vec<_> = [true, false]
        .into_iter()
        .map(|fail_first| {
            let d = d.clone();
            thread::spawn(move || channel_reader(d, ry, fail_first, p, msgs))
        })
        .collect();
    let killer = {
        let d = d.clone();
        thread::spawn(move || {
            thread::yield_now();
            let mut g = d.lock().unwrap();
            let Dom { reg, table, .. } = &mut *g;
            let _ = table.close(&mut reg.cx(), ry);
        })
    };
    // the writer: the last message, then (when `closer`) the peer's close
    let closer = {
        let d = d.clone();
        thread::spawn(move || {
            {
                let mut g = d.lock().unwrap();
                let Dom { reg, table, .. } = &mut *g;
                let e = ipc::event_create(&mut reg.cx(), table).unwrap();
                ipc::channel_write(&mut reg.cx(), table, x, &[msgs - 1; 8], &[e]).unwrap();
            }
            if closer {
                thread::yield_now();
                let mut g = d.lock().unwrap();
                let Dom { reg, table, .. } = &mut *g;
                let _ = table.close(&mut reg.cx(), x);
            }
        })
    };
    for t in readers {
        t.join().unwrap();
    }
    killer.join().unwrap();
    closer.join().unwrap();
    let mut g = d.lock().unwrap();
    let Dom {
        reg,
        table,
        jobs,
        delivered,
    } = &mut *g;
    while let Ok(r) = ipc::channel_read_in(&mut reg.cx(), table, y, 64, 4, jobs) {
        delivered.push(r.data);
    }
    // (two readers of one end: a read that skipped a held message may deliver a later one first, SYSCALLS "Two readers of one end"; each message is
    // delivered exactly once)
    let mut ids: Vec<u8> = delivered.iter().map(|m| m[0]).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        (0..msgs).collect::<Vec<u8>>(),
        "every message delivered once (a lost message is missing here, a doubled one twice)"
    );
    table.drain(&mut reg.cx());
    while !reg.release_step(1 << 20) {}
    assert_eq!(
        reg.live(),
        0,
        "nothing left alive once every handle is closed"
    );
}

const STREAM: u8 = 24;

fn socket_reader(d: Arc<Mutex<Dom>>, t: Handle, fail_first: bool, p: Protocol) {
    let mut fail = fail_first;
    for _ in 0..6 {
        // (IPK2: the claim takes the end's pages and holds them; another reader of the end is told SHOULD_WAIT until it commits or aborts)
        let (mut claim, copied) = {
            let mut g = d.lock().unwrap();
            let Dom { reg, table, .. } = &mut *g;
            match ipc::socket_claim(&mut reg.cx(), table, t, 7) {
                Ok(c) => {
                    let bytes: Vec<u8> = c.slices().flatten().copied().collect();
                    (c, bytes)
                }
                Err(Status::ShouldWait) => {
                    drop(g);
                    thread::yield_now();
                    continue;
                }
                Err(_) => return,
            }
        };
        thread::yield_now();
        let failed = std::mem::take(&mut fail);
        let mut g = d.lock().unwrap();
        let Dom {
            reg,
            jobs,
            delivered,
            ..
        } = &mut *g;
        if failed && p == Protocol::PeekCopyCommit {
            // (the copy failed: the pages go back as they were)
            ipc::socket_abort(&mut reg.cx(), &mut claim);
            continue;
        }
        // (`CommitAfterFailedCopy`: a failed copy that commits anyway loses what it took)
        match ipc::socket_commit(&mut reg.cx(), &mut claim, jobs) {
            Ok(()) => {
                if !failed {
                    delivered.push(copied)
                }
            }
            Err(_) => return,
        }
    }
}

fn socket_model(p: Protocol) {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (s, t) = ipc::socket_create(&mut reg.cx(), &mut table).unwrap();
    let rt = table
        .duplicate(&mut reg.cx(), t, abi::rights::Rights::SOCKET)
        .unwrap();
    let data: Vec<u8> = (0..STREAM).collect();
    ipc::socket_write(&mut reg.cx(), &table, s, &data[..12]).unwrap();
    let d = Arc::new(Mutex::new(Dom {
        reg,
        table,
        jobs: Jobs::new(),
        delivered: Vec::new(),
    }));
    let readers: Vec<_> = [true, false]
        .into_iter()
        .map(|fail_first| {
            let d = d.clone();
            thread::spawn(move || socket_reader(d, rt, fail_first, p))
        })
        .collect();
    let writer = {
        let d = d.clone();
        let rest = data[12..].to_vec();
        thread::spawn(move || {
            for chunk in rest.chunks(6) {
                let mut g = d.lock().unwrap();
                let Dom { reg, table, .. } = &mut *g;
                ipc::socket_write(&mut reg.cx(), table, s, chunk).unwrap();
                drop(g);
                thread::yield_now();
            }
        })
    };
    let killer = {
        let d = d.clone();
        thread::spawn(move || {
            thread::yield_now();
            thread::yield_now();
            let mut g = d.lock().unwrap();
            let Dom { reg, table, .. } = &mut *g;
            let _ = table.close(&mut reg.cx(), rt);
        })
    };
    for r in readers {
        r.join().unwrap();
    }
    writer.join().unwrap();
    killer.join().unwrap();
    let mut g = d.lock().unwrap();
    let Dom {
        reg,
        table,
        jobs,
        delivered,
    } = &mut *g;
    while let Ok(b) = ipc::socket_read_in(&mut reg.cx(), table, t, 64, jobs) {
        if b.is_empty() {
            break;
        }
        delivered.push(b);
    }
    assert_eq!(
        delivered.concat(),
        data,
        "the stream delivered once, in order, each reader's bytes the ones its commit removed"
    );
    table.drain(&mut reg.cx());
    while !reg.release_step(1 << 20) {}
    assert_eq!(reg.live(), 0);
}

#[test]
fn channel_reads_lose_nothing_and_deliver_once() {
    shuttle::check_random(|| channel_model(Protocol::PeekCopyCommit, 3, true), 20000);
    shuttle::check_pct(|| channel_model(Protocol::PeekCopyCommit, 3, true), 5000, 3);
}

#[test]
fn stream_reads_lose_nothing_and_keep_the_order() {
    shuttle::check_random(|| socket_model(Protocol::PeekCopyCommit), 20000);
    shuttle::check_pct(|| socket_model(Protocol::PeekCopyCommit), 5000, 3);
}

#[test]
#[should_panic(expected = "every message delivered once")]
fn negative_control_take_then_copy_loses_a_message() {
    shuttle::check_random(|| channel_model(Protocol::TakeThenCopy, 3, true), 20000);
}

#[test]
#[should_panic(expected = "the stream delivered once")]
fn negative_control_a_failed_copy_that_commits_loses_stream_bytes() {
    shuttle::check_random(|| socket_model(Protocol::CommitAfterFailedCopy), 20000);
}
