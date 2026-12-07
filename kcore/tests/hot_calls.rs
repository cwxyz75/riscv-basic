//! The hot calls over a view with no `&mut Registry` (OSP4 part 3), one thread: what each takes out under a lock comes back on a failed copy, what the
//! caller copies after the lock is what the commit removes, and a call that would need to allocate under a lock answers `Full` before it changed
//! anything (the kernel then runs the full path). The concurrency of the same calls is `hot_concurrency` (loom and shuttle).
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::hot;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::observe::{Answer, View};

fn world() -> (Kobjs, HandleTable, Jobs) {
    (
        Kobjs::new(),
        HandleTable::new(kcore::handle::MAX_SLOTS),
        Jobs::new(),
    )
}

/// The ledger of a poll's context (the test's own `Jobs`).
fn ledger(j: &mut Jobs) -> &mut dyn kcore::job::JobsAt {
    j
}

/// A view of the caller's own (it may not grow anything under a lock), over `reg`'s shared part, with `ans`.
fn view<'a>(reg: &'a Kobjs, ans: &'a mut Answer) -> View<'a, KObj> {
    ans.fit(reg.shared()).unwrap();
    View::new(reg.shared(), &reg.timers, ans)
}

#[test]
fn a_read_whose_copy_fails_puts_the_message_and_its_handles_back() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = channel_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev = event_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev_obj = t.get(ev).unwrap().obj;
    let mut ans = Answer::new();
    {
        let mut v = view(&reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"hello".to_vec(), &[ev], &mut jobs, None).unwrap();
    }
    assert_eq!(
        t.get(ev),
        Err(Status::BadHandle),
        "the handle moved with the message"
    );
    let before = t.len();
    // a copy of the bytes that fails: the read held the message and gives it back, its handles never left it
    let mut seen = Vec::new();
    let r = {
        let mut v = view(&reg, &mut ans);
        hot::channel_read(
            &mut v,
            &mut t,
            b,
            None,
            (64, 4),
            &mut jobs,
            (
                |d: &[u8]| {
                    seen.push(d.to_vec());
                    Err(Status::InvalidArgs)
                },
                |_: &[Handle]| panic!("no handles move after a failed copy"),
            ),
            &mut |_| panic!("not a call"),
        )
    };
    assert_eq!(r.err(), Some(HotError::Status(Status::InvalidArgs)));
    assert_eq!(seen, [b"hello".to_vec()], "the copy saw the bytes");
    assert_eq!(t.len(), before);
    // a write of the handle numbers that fails: the handle was in the reader's table while it ran, and goes back into the message
    let mut put = Vec::new();
    let r = {
        let mut v = view(&reg, &mut ans);
        hot::channel_read(
            &mut v,
            &mut t,
            b,
            None,
            (64, 4),
            &mut jobs,
            (
                |_: &[u8]| Ok(()),
                |h: &[Handle]| {
                    put.push(h.len());
                    Err(Status::InvalidArgs)
                },
            ),
            &mut |_| panic!("not a call"),
        )
    };
    assert_eq!(r.err(), Some(HotError::Status(Status::InvalidArgs)));
    assert_eq!(put, [1], "the handle numbers were written from the table");
    assert_eq!(t.len(), before, "the handle left the reader's table again");
    // (the message is whole again: the full path reads it, with its handle)
    let got = channel_read_in(&mut reg, &mut t, b, 64, 4, &mut jobs).unwrap();
    assert_eq!(got.data, b"hello");
    assert_eq!(got.handles.len(), 1);
    assert_eq!(t.get(got.handles[0]).unwrap().obj, ev_obj);
    assert!(ans.is_empty(), "nothing was left for the full path");
    reg.obs_audit().unwrap();
}

#[test]
fn a_hot_read_takes_the_oldest_and_commits_once() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = channel_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&reg, &mut ans);
    for m in [&b"one"[..], b"two"] {
        hot::channel_write(&mut v, &mut t, a, m.to_vec(), &[], &mut jobs, None).unwrap();
    }
    let read = |v: &mut View<'_, KObj>, t: &mut HandleTable, jobs: &mut Jobs| {
        hot::channel_read(
            v,
            t,
            b,
            None,
            (64, 0),
            jobs,
            (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
            &mut |_| {},
        )
    };
    assert_eq!(read(&mut v, &mut t, &mut jobs).unwrap().data, b"one");
    assert_eq!(read(&mut v, &mut t, &mut jobs).unwrap().data, b"two");
    assert_eq!(
        read(&mut v, &mut t, &mut jobs).err(),
        Some(HotError::Status(Status::ShouldWait))
    );
    // a message too big for the buffer is refused with its sizes, and stays
    hot::channel_write(&mut v, &mut t, a, vec![7; 40], &[], &mut jobs, None).unwrap();
    assert_eq!(
        hot::channel_read(
            &mut v,
            &mut t,
            b,
            None,
            (8, 0),
            &mut jobs,
            (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
            &mut |_| {}
        )
        .err(),
        Some(HotError::TooSmall {
            bytes: 40,
            handles: 0
        })
    );
    assert!(reg.meter() > 0);
    let got = channel_read_in(&mut reg, &mut t, b, 64, 0, &mut jobs).unwrap();
    assert_eq!(got.data.len(), 40);
    assert_eq!(reg.meter(), 0, "every message read was credited");
}

#[test]
fn a_queue_at_its_capacity_answers_full_and_the_full_path_grows_it() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = channel_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev = event_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let mut n = 0u8;
    loop {
        let mut v = view(&reg, &mut ans);
        match hot::channel_write(&mut v, &mut t, a, vec![n], &[], &mut jobs, None) {
            Ok(()) => n += 1,
            Err(e) => {
                assert_eq!(e, HotError::Full(Full::QueueRoom));
                break;
            }
        }
        assert!(n < 200, "the queue never filled");
    }
    assert!(n >= 4, "the first queue holds QUEUE_FIRST");
    // the refused write changed nothing: a write with a handle is refused the same way and the handle stays in the table
    {
        let mut v = view(&reg, &mut ans);
        assert_eq!(
            hot::channel_write(&mut v, &mut t, a, vec![99], &[ev], &mut jobs, None),
            Err(HotError::Full(Full::QueueRoom))
        );
    }
    assert!(t.get(ev).is_ok(), "the handle was not moved");
    // the full path makes the room, and every message is there in order
    channel_write_in(&mut reg, &mut t, a, &[n], &[ev], &mut jobs).unwrap();
    for k in 0..=n {
        let got = channel_read_in(&mut reg, &mut t, b, 8, 1, &mut jobs).unwrap();
        assert_eq!(got.data, [k]);
    }
    reg.obs_audit().unwrap();
}

#[test]
fn a_poll_whose_copy_fails_puts_every_packet_back_in_order() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let payload = |k: u8| [k; abi::port_packet::PAYLOAD_BYTES];
    {
        let mut v = view(&reg, &mut ans);
        for k in 1..=3u8 {
            hot::port_queue(&mut v, &t, port, u64::from(k), payload(k), &mut jobs).unwrap();
        }
    }
    let keys = |items: &[PortItem]| -> Vec<u64> {
        items
            .iter()
            .map(|i| match i {
                PortItem::User { key, .. } => *key,
                PortItem::Signal { key, .. } => *key,
            })
            .collect()
    };
    let mut out = Vec::new();
    let mut seen = Vec::new();
    {
        let mut v = view(&reg, &mut ans);
        let r = hot::port_poll(
            &mut v,
            &t,
            port,
            (2, true),
            &mut out,
            &mut jobs,
            |items, _| {
                seen = keys(items);
                Err(Status::InvalidArgs)
            },
            ledger,
        );
        assert_eq!(r, Err(HotError::Status(Status::InvalidArgs)));
    }
    assert_eq!(seen, [1, 2], "the copy saw the two oldest");
    let meter = reg.meter();
    {
        let mut v = view(&reg, &mut ans);
        let n = hot::port_poll(
            &mut v,
            &t,
            port,
            (2, true),
            &mut out,
            &mut jobs,
            |_, _| Ok(()),
            ledger,
        )
        .unwrap();
        assert_eq!(n, 2);
    }
    assert_eq!(keys(&out), [1, 2], "put back at the head, in order");
    assert!(reg.meter() < meter, "the commit credited the packets taken");
    // the last one, on the full path
    let rest = port_poll_many_in(&mut reg, &t, port, &mut jobs, 8, true).unwrap();
    assert_eq!(keys(&rest), [3]);
    assert_eq!(reg.meter(), 0);
    reg.obs_audit().unwrap();
}

#[test]
fn socket_bytes_move_in_and_a_failed_copy_takes_nothing() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = socket_create_in(&mut reg, &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&reg, &mut ans);
    assert_eq!(
        hot::socket_write(&mut v, &t, a, b"abcdef".to_vec(), &mut jobs),
        Ok(6)
    );
    let mut buf = Vec::new();
    assert_eq!(
        hot::socket_read(&mut v, &t, b, 4, &mut buf, &mut jobs, |_| Err(
            Status::InvalidArgs
        )),
        Err(HotError::Status(Status::InvalidArgs))
    );
    let mut got = Vec::new();
    assert_eq!(
        hot::socket_read(&mut v, &t, b, 4, &mut buf, &mut jobs, |d| {
            got.extend_from_slice(d);
            Ok(())
        }),
        Ok(4)
    );
    assert_eq!(got, b"abcd", "the failed copy took nothing");
    // (the buffer holds bytes and has no room made beyond them: a hot write that does not fit goes to the full path)
    let r = hot::socket_write(&mut v, &t, a, vec![1; 4096], &mut jobs);
    assert!(
        matches!(r, Ok(_) | Err(HotError::Full(Full::SocketRoom))),
        "{r:?}"
    );
}
