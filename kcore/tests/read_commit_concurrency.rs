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

/// What a RIGHTS reader delivered at one commit: the bytes it copied and the object of the record it took, if it took one.
type RightsDelivery = (Vec<u8>, Option<kcore::object::ObjId>);

/// OQ2: a reader of a stream whose end carries rights records (`socket_create_rights`): claim with RIGHTS (the pages and, when the bytes reach a record's first byte, the record),
/// copy with the lock let go (the claim is **held across the yield**, a deferred commit: the other reader is told SHOULD_WAIT meanwhile), then commit (the record leaves the ring, its
/// handle goes into the table) or abort (the first copy of one reader fails: the bytes and the record stay).
fn rights_reader(
    d: Arc<Mutex<Dom>>,
    delivered: Arc<Mutex<Vec<RightsDelivery>>>,
    t: Handle,
    fail_first: bool,
) {
    let mut fail = fail_first;
    for _ in 0..8 {
        let (mut claim, copied) = {
            let mut g = d.lock().unwrap();
            let Dom { reg, table, .. } = &mut *g;
            if table.reserve(1).is_err() {
                return;
            }
            match ipc::socket_claim_rights(&mut reg.cx(), table, t, 7, Some(true)) {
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
            reg, table, jobs, ..
        } = &mut *g;
        if failed {
            ipc::socket_abort(&mut reg.cx(), &mut claim);
            continue;
        }
        match ipc::socket_commit_rights(&mut reg.cx(), &mut claim, jobs) {
            Ok(entry) => {
                if let Some(e) = entry {
                    table.insert(reg, e.obj, e.rights).unwrap();
                }
                delivered
                    .lock()
                    .unwrap()
                    .push((copied, entry.map(|e| e.obj)));
            }
            Err(_) => return,
        }
    }
}

/// Three writes of two bytes each, each carrying an event (the stream's bytes `2k`, `2k + 1` and the record whose first byte is `2k`): the first before the readers run, the others
/// by a writer beside them. Whatever the interleaving, aborts and deferred commits included: every record is delivered **once**, by the read whose bytes include its first byte
/// (never before the byte), no read takes two, and the stream is delivered once in order.
fn rights_model() {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (s, t) = ipc::socket_create_rights(&mut reg.cx(), &mut table).unwrap();
    let rt = table
        .duplicate(&mut reg.cx(), t, abi::rights::Rights::SOCKET)
        .unwrap();
    let events: Vec<Handle> = (0..3)
        .map(|_| ipc::event_create(&mut reg.cx(), &mut table).unwrap())
        .collect();
    let objs: Vec<kcore::object::ObjId> =
        events.iter().map(|&e| table.get(e).unwrap().obj).collect();
    ipc::socket_write_rights(&mut reg.cx(), &mut table, s, events[0], &[0, 1]).unwrap();
    let d = Arc::new(Mutex::new(Dom {
        reg,
        table,
        jobs: Jobs::new(),
        delivered: Vec::new(),
    }));
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let readers: Vec<_> = [true, false]
        .into_iter()
        .map(|fail_first| {
            let (d, out) = (d.clone(), delivered.clone());
            thread::spawn(move || rights_reader(d, out, rt, fail_first))
        })
        .collect();
    let writer = {
        let d = d.clone();
        let rest = events[1..].to_vec();
        thread::spawn(move || {
            for (i, e) in rest.into_iter().enumerate() {
                let k = 1 + i as u8;
                let mut g = d.lock().unwrap();
                let Dom { reg, table, .. } = &mut *g;
                ipc::socket_write_rights(&mut reg.cx(), table, s, e, &[2 * k, 2 * k + 1]).unwrap();
                drop(g);
                thread::yield_now();
            }
        })
    };
    for r in readers {
        r.join().unwrap();
    }
    writer.join().unwrap();
    let mut g = d.lock().unwrap();
    let Dom {
        reg, table, jobs, ..
    } = &mut *g;
    let mut got = delivered.lock().unwrap().clone();
    // (what the readers left: read by the test, with room)
    loop {
        table.reserve(1).unwrap();
        match ipc::socket_read_rights(&mut reg.cx(), table, t, 64) {
            Ok((b, _)) if b.is_empty() => break,
            Ok((b, h)) => {
                let obj = h.map(|h| table.get(h).unwrap().obj);
                got.push((b, obj));
            }
            Err(_) => break,
        }
    }
    let _ = jobs;
    let stream: Vec<u8> = got.iter().flat_map(|(b, _)| b.iter().copied()).collect();
    assert_eq!(
        stream,
        (0u8..6).collect::<Vec<_>>(),
        "the stream delivered once, in order"
    );
    let mut seen = Vec::new();
    for (bytes, rec) in &got {
        if let Some(o) = rec {
            let k = objs
                .iter()
                .position(|x| x == o)
                .expect("a record of a sent event");
            assert!(
                bytes.contains(&(2 * k as u8)),
                "a record delivered with a read that does not include its first byte"
            );
            assert!(!seen.contains(&k), "a record delivered twice");
            seen.push(k);
        }
        // (a read ends at the end of the span of the record it takes: it takes the first byte of one at most)
        let firsts = bytes.iter().filter(|b| **b % 2 == 0).count();
        assert!(firsts <= 1, "a read took more than one record's span");
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![0, 1, 2], "every record delivered once");
    table.drain(&mut reg.cx());
    while !reg.release_step(1 << 20) {}
    assert_eq!(
        reg.live(),
        0,
        "nothing left alive once every handle is closed"
    );
}

#[test]
fn rights_reads_deliver_every_record_once_with_its_byte() {
    shuttle::check_random(rights_model, 20000);
    shuttle::check_pct(rights_model, 5000, 3);
}

/// OQ4: a peek that walks a queue with a rising `from` cursor (`channel_read` PEEK|DUP|FROM) against two readers that take, fail a copy (the message goes back) and commit. The
/// peeker's buffer is 3 bytes for 8-byte messages, so `channel_peek_rest` copies the message in slices with the end's lock let go between them, and a reader may take or hold the
/// message in between (the peek then begins again on the front message of its `from`). Whatever the schedule, each look returns a serial at or above the cursor, **the bytes it copied are
/// those of the message of that serial** (every slice, whole: a restart never leaves slices of two messages), and the entries it copied are that message's own (one event each). The
/// serials seen rise by construction of the cursor; what the model checks is that a look under readers' take, hold and put-back answers a message that is really there with its own bytes.
fn peek_from_model() {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg.cx(), &mut table).unwrap();
    for id in 0..3u8 {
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
            thread::spawn(move || channel_reader(d, y, fail_first, Protocol::PeekCopyCommit, 3))
        })
        .collect();
    let peeker = {
        let d = d.clone();
        thread::spawn(move || {
            let mut from = 0u64;
            let mut seen: Vec<u64> = Vec::new();
            for _ in 0..4 {
                let r = {
                    let mut g = d.lock().unwrap();
                    let Dom { reg, table, .. } = &mut *g;
                    let mut buf = [0u8; 3];
                    let mut dup = Vec::with_capacity(abi::limits::MAX_MSG_HANDLES);
                    let mut got = [0u8; 8];
                    let r = ipc::channel_peek_dup_from(
                        &mut reg.cx(),
                        table,
                        y,
                        (8, Some(from)),
                        &mut buf,
                        &mut |off, b| {
                            got[off..off + b.len()].copy_from_slice(b);
                            Ok(())
                        },
                        &mut dup,
                    );
                    r.map(|(_, nh, serial)| (nh, serial, got, dup.len()))
                };
                thread::yield_now();
                match r {
                    Ok((nh, serial, got, ndup)) => {
                        assert!(serial >= from, "the serial is at or above the cursor");
                        assert!(!seen.contains(&serial), "no message is seen twice");
                        assert_eq!(
                            got[0] as u64, serial,
                            "the bytes are the message of that serial's"
                        );
                        assert_eq!((nh, ndup), (1, 1), "its own entry");
                        seen.push(serial);
                        from = serial + 1;
                    }
                    Err(_) => break,
                }
            }
        })
    };
    for t in readers {
        t.join().unwrap();
    }
    peeker.join().unwrap();
    let mut g = d.lock().unwrap();
    let Dom { reg, table, .. } = &mut *g;
    table.drain(&mut reg.cx());
    while !reg.release_step(1 << 20) {}
    assert_eq!(
        reg.live(),
        0,
        "nothing left alive once every handle is closed"
    );
}

#[test]
fn a_peek_with_a_rising_cursor_sees_no_message_twice() {
    shuttle::check_random(peek_from_model, 20000);
    shuttle::check_pct(peek_from_model, 5000, 3);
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

/// How the record service's order is run in [`unixrec_model`] (OQ7, OD465/OD467).
#[derive(Clone, Copy, PartialEq)]
enum Unixrec {
    /// The library's order: a claimant takes the messages older than its claim, then the server parks the next state; a reader walks the queue with a cursor, skips a message whose
    /// handle is gone, takes the last, and walks again when the last it saw was not usable.
    Whole,
    /// A trim that takes the newest too (`front <= claim`): a reader finds nothing when it looks between the trim and the next park.
    TrimsNewest,
    /// A reader that ends its walk on a handle that is gone (the first draft of `fetch`).
    NoSkip,
    /// A reader that takes the first message and not the last (the older state).
    ReadsFront,
}

/// OQ7 over the real queue: `R`'s channel holds one message per state (the version in its byte, one event as its handle); one thread is the claimants (each: take every message older than
/// the version it was granted at, then the server parks the next state and the version rises), two are readers (a look at the version first; then the walk with `from`: a peek that copies the
/// entry, and, with the lock let go, the duplicate of the entry, which is none when a claimant's take has closed the last reference). Whatever the schedule, **a reader gets a state whose
/// version is not older than the version it saw at its start, and the handle it duplicated is the object of that very state** (never one version's body with another's handle), and no reader
/// ends in an error. Controls: a trim of the newest, a reader that ends on a gone handle, a reader of the front message.
fn unixrec_model(p: Unixrec) {
    let mut reg = kcore::ipc::KOwned::new();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg.cx(), &mut table).unwrap();
    // the objects of the states, by version (index = version - 1)
    let mut objs = Vec::new();
    let e = ipc::event_create(&mut reg.cx(), &mut table).unwrap();
    objs.push(table.get(e).unwrap().obj);
    ipc::channel_write(&mut reg.cx(), &mut table, x, &[1], &[e]).unwrap();
    struct U {
        dom: Dom,
        objs: Vec<kcore::object::ObjId>,
        ver: u8,
    }
    let u = Arc::new(Mutex::new(U {
        dom: Dom {
            reg,
            table,
            jobs: Jobs::new(),
            delivered: Vec::new(),
        },
        objs,
        ver: 1,
    }));
    // the claimants: two commits in turn (the claim is exclusive: one thread)
    let claimants = {
        let u = u.clone();
        thread::spawn(move || {
            for _ in 0..2 {
                let claim = u.lock().unwrap().ver;
                // the trim: take the front message while it is older than the claim (or, with the control, not newer)
                loop {
                    let mut g = u.lock().unwrap();
                    let U { dom, .. } = &mut *g;
                    let Dom {
                        reg, table, jobs, ..
                    } = dom;
                    let mut buf = [0u8; 4];
                    let mut front = 0u8;
                    if ipc::channel_peek_copy(&mut reg.cx(), table, y, 4, &mut buf, &mut |_, b| {
                        front = b[0];
                        Ok(())
                    })
                    .is_err()
                    {
                        break;
                    }
                    let takes = if p == Unixrec::TrimsNewest {
                        front <= claim
                    } else {
                        front < claim
                    };
                    if !takes {
                        break;
                    }
                    match ipc::channel_read_in(&mut reg.cx(), table, y, 4, 4, jobs) {
                        Ok(r) => {
                            for h in r.handles {
                                let _ = table.close(&mut reg.cx(), h);
                            }
                        }
                        Err(_) => break,
                    }
                    drop(g);
                    thread::yield_now();
                }
                thread::yield_now();
                // the server parks the next state, then the version rises
                let mut g = u.lock().unwrap();
                let U { dom, objs, ver } = &mut *g;
                let Dom { reg, table, .. } = dom;
                let e = ipc::event_create(&mut reg.cx(), table).unwrap();
                objs.push(table.get(e).unwrap().obj);
                *ver += 1;
                ipc::channel_write(&mut reg.cx(), table, x, &[*ver], &[e]).unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let u = u.clone();
            thread::spawn(move || {
                let began = u.lock().unwrap().ver;
                for _walk in 0..4 {
                    let mut from = 0u64;
                    // (the last state this walk could use: its version and the object its handle is)
                    let mut last: Option<(u8, kcore::object::ObjId)> = None;
                    let mut bad_last = false;
                    loop {
                        let r = {
                            let mut g = u.lock().unwrap();
                            let Dom { reg, table, .. } = &mut g.dom;
                            let mut buf = [0u8; 4];
                            let mut dup = Vec::with_capacity(abi::limits::MAX_MSG_HANDLES);
                            let mut got = [0u8; 4];
                            ipc::channel_peek_dup_from(
                                &mut reg.cx(),
                                table,
                                y,
                                (4, Some(from)),
                                &mut buf,
                                &mut |off, b| {
                                    got[off..off + b.len()].copy_from_slice(b);
                                    Ok(())
                                },
                                &mut dup,
                            )
                            .map(|(_, _, serial)| (serial, got[0], dup.clone()))
                        };
                        // (the lock is let go between the look and the duplicate: a claimant's take may close the last reference)
                        thread::yield_now();
                        let Ok((serial, ver, entries)) = r else { break };
                        from = serial + 1;
                        let mut g = u.lock().unwrap();
                        let U { dom, objs, .. } = &mut *g;
                        let Dom { reg, table, .. } = dom;
                        let mut dup_obj = None;
                        for en in entries {
                            if let Ok(Some(h)) = ipc::socket_dup_entry(&mut reg.cx(), table, en) {
                                dup_obj = Some(table.get(h).unwrap().obj);
                                let _ = table.close(&mut reg.cx(), h);
                            }
                        }
                        match dup_obj {
                            Some(o) => {
                                assert_eq!(
                                    o,
                                    objs[ver as usize - 1],
                                    "a state's body is paired with the handle of another state"
                                );
                                bad_last = false;
                                if p == Unixrec::ReadsFront {
                                    last = last.or(Some((ver, o)));
                                } else {
                                    last = Some((ver, o));
                                }
                            }
                            None => {
                                assert!(
                                    p != Unixrec::NoSkip,
                                    "a gone handle ended the walk"
                                );
                                bad_last = true;
                            }
                        }
                    }
                    if !bad_last {
                        if let Some((v, _)) = last {
                            assert!(
                                v >= began,
                                "a reader got version {v}, older than the {began} it saw at its start"
                            );
                            return;
                        }
                    }
                }
                panic!("a reader found no usable state");
            })
        })
        .collect();
    for t in readers {
        t.join().unwrap();
    }
    claimants.join().unwrap();
    let mut g = u.lock().unwrap();
    let Dom { reg, table, .. } = &mut g.dom;
    table.drain(&mut reg.cx());
    while !reg.release_step(1 << 20) {}
    assert_eq!(
        reg.live(),
        0,
        "nothing left alive once every handle is closed"
    );
}

#[test]
fn a_record_reader_gets_a_whole_current_state_under_commits_and_trims() {
    shuttle::check_random(|| unixrec_model(Unixrec::Whole), 20000);
    shuttle::check_pct(|| unixrec_model(Unixrec::Whole), 5000, 3);
}

#[test]
#[should_panic(expected = "found no usable state")]
fn negative_control_a_trim_of_the_newest_state_leaves_a_reader_nothing() {
    shuttle::check_random(|| unixrec_model(Unixrec::TrimsNewest), 20000);
}

#[test]
#[should_panic(expected = "a gone handle ended the walk")]
fn negative_control_a_reader_that_ends_on_a_gone_handle_fails() {
    shuttle::check_random(|| unixrec_model(Unixrec::NoSkip), 20000);
}

#[test]
#[should_panic(expected = "older than the")]
fn negative_control_a_reader_of_the_front_message_gets_an_older_state() {
    shuttle::check_random(|| unixrec_model(Unixrec::ReadsFront), 20000);
}
