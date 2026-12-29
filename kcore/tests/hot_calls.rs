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

fn world() -> (kcore::ipc::KOwned, HandleTable, Jobs) {
    (
        kcore::ipc::KOwned::new(),
        HandleTable::new(kcore::handle::MAX_SLOTS),
        Jobs::new(),
    )
}

/// The ledger of a poll's context (the test's own `Jobs`).
fn ledger(j: &mut Jobs) -> &mut dyn kcore::job::JobsAt {
    j
}

/// A view of the caller's own (it may not grow anything under a lock), over `reg`'s shared part, with `ans`.
fn view<'a>(
    reg: &'a kcore::object::Registry<kcore::ipc::KObj>,
    ans: &'a mut Answer,
) -> View<'a, KObj> {
    ans.fit(reg.shared()).unwrap();
    View::new(reg.shared(), &reg.timers, ans)
}

/// A channel whose two ends have had a message each, by the full path, and read back: the maps of an end hold no block until its first message (KLIM15), and a
/// hot write that finds none answers `Full(QueueRoom)` (the first test below), so the tests of the hot calls begin with the floors made.
fn floored_pair(
    reg: &mut kcore::ipc::KOwned,
    t: &mut HandleTable,
    jobs: &mut Jobs,
) -> (Handle, Handle) {
    let (a, b) = channel_create_in(&mut reg.cx(), t, &mut Quota::uncharged(jobs)).unwrap();
    for (from, to) in [(a, b), (b, a)] {
        channel_write_in(&mut reg.cx(), t, from, &[0], &[], jobs).unwrap();
        channel_read_in(&mut reg.cx(), t, to, 8, 0, jobs).unwrap();
    }
    (a, b)
}

/// KLIM15: the first message of an end is not a hot write's (the maps hold no block, and a hot write never allocates under a lock): it answers `Full(QueueRoom)`
/// with nothing changed, the full path makes the floor and queues the message, and the next writes are hot.
#[test]
fn the_first_message_of_an_end_is_the_full_paths_and_the_next_are_hot() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) =
        channel_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        assert_eq!(
            hot::channel_write(&mut v, &mut t, a, b"one".to_vec(), &[], &mut jobs),
            Err(HotError::Full(Full::QueueRoom))
        );
    }
    assert_eq!(
        reg.cx().queued_bytes_scan(),
        0,
        "the refused write charged nothing"
    );
    channel_write_in(&mut reg.cx(), &mut t, a, b"one", &[], &mut jobs).unwrap();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"two".to_vec(), &[], &mut jobs).unwrap();
    }
    for want in [&b"one"[..], b"two"] {
        let got = channel_read_in(&mut reg.cx(), &mut t, b, 8, 0, &mut jobs).unwrap();
        assert_eq!(got.data, want);
    }
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

#[test]
fn a_read_whose_copy_fails_puts_the_message_and_its_handles_back() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev_obj = t.get(ev).unwrap().obj;
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"hello".to_vec(), &[ev], &mut jobs).unwrap();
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
        let mut v = view(&reg.reg, &mut ans);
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
        let mut v = view(&reg.reg, &mut ans);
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
    let got = channel_read_in(&mut reg.cx(), &mut t, b, 64, 4, &mut jobs).unwrap();
    assert_eq!(got.data, b"hello");
    assert_eq!(got.handles.len(), 1);
    assert_eq!(t.get(got.handles[0]).unwrap().obj, ev_obj);
    assert!(ans.is_empty(), "nothing was left for the full path");
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

#[test]
fn a_hot_read_takes_the_oldest_and_commits_once() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let mut ans = Answer::new();
    let mut v = view(&reg.reg, &mut ans);
    for m in [&b"one"[..], b"two"] {
        hot::channel_write(&mut v, &mut t, a, m.to_vec(), &[], &mut jobs).unwrap();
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
    hot::channel_write(&mut v, &mut t, a, vec![7; 40], &[], &mut jobs).unwrap();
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
    assert!(reg.cx().queued_bytes_scan() > 0);
    let got = channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).unwrap();
    assert_eq!(got.data.len(), 40);
    assert_eq!(
        reg.cx().queued_bytes_scan(),
        0,
        "every message read was credited"
    );
}

#[test]
fn a_queue_at_its_capacity_answers_full_and_the_full_path_grows_it() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let mut n = 0u8;
    loop {
        let mut v = view(&reg.reg, &mut ans);
        match hot::channel_write(&mut v, &mut t, a, vec![n], &[], &mut jobs) {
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
        let mut v = view(&reg.reg, &mut ans);
        assert_eq!(
            hot::channel_write(&mut v, &mut t, a, vec![99], &[ev], &mut jobs),
            Err(HotError::Full(Full::QueueRoom))
        );
    }
    assert!(t.get(ev).is_ok(), "the handle was not moved");
    // the full path makes the room, and every message is there in order
    channel_write_in(&mut reg.cx(), &mut t, a, &[n], &[ev], &mut jobs).unwrap();
    for k in 0..=n {
        let got = channel_read_in(&mut reg.cx(), &mut t, b, 8, 1, &mut jobs).unwrap();
        assert_eq!(got.data, [k]);
    }
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

#[test]
fn a_poll_whose_copy_fails_puts_every_packet_back_in_order() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let payload = |k: u8| [k; abi::port_packet::PAYLOAD_BYTES];
    {
        let mut v = view(&reg.reg, &mut ans);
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
    let mut round = hot::PollRound::EMPTY;
    let mut seen = Vec::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        let r = hot::port_poll(
            &mut v,
            &t,
            port,
            (2, true),
            &mut round,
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
    let meter = reg.cx().queued_bytes_scan();
    {
        let mut v = view(&reg.reg, &mut ans);
        let n = hot::port_poll(
            &mut v,
            &t,
            port,
            (2, true),
            &mut round,
            &mut jobs,
            |_, _| Ok(()),
            ledger,
        )
        .unwrap();
        assert_eq!(n, 2);
    }
    assert_eq!(
        keys(round.items()),
        [1, 2],
        "put back at the head, in order"
    );
    assert!(
        reg.cx().queued_bytes_scan() < meter,
        "the commit credited the packets taken"
    );
    // the last one, on the full path
    let rest = port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true).unwrap();
    assert_eq!(keys(&rest), [3]);
    assert_eq!(reg.cx().queued_bytes_scan(), 0);
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// WN4: another poller's whole call runs during the first round's copy: each sees the packets oldest
/// first, and between them every packet once.
#[test]
fn two_pollers_interleaving_rounds_each_see_the_oldest_first() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    for k in 0..40u64 {
        let payload = [0; abi::port_packet::PAYLOAD_BYTES];
        port_queue_in(&mut reg.cx(), &t, port, k, payload, &mut jobs).unwrap();
    }
    let mut a = Vec::new();
    let mut b = Vec::new();
    let mut jobs_b = Jobs::new();
    let mut ans = Answer::new();
    let got = hot::poll_rounds(24, |done, want, round| {
        let mut v = view(&reg.reg, &mut ans);
        hot::port_poll(
            &mut v,
            &t,
            port,
            (want, true),
            round,
            &mut jobs,
            |items, _| {
                a.extend(keys_of(items));
                // (the other poller takes two rounds while the first's copy is in flight, once)
                if done == 0 {
                    let mut ans = Answer::new();
                    hot::poll_rounds(16, |_, want, round| {
                        let mut v = view(&reg.reg, &mut ans);
                        hot::port_poll(
                            &mut v,
                            &t,
                            port,
                            (want, true),
                            round,
                            &mut jobs_b,
                            |items, _| {
                                b.extend(keys_of(items));
                                Ok(())
                            },
                            ledger,
                        )
                    })
                    .unwrap();
                }
                Ok(())
            },
            ledger,
        )
    });
    assert_eq!(got, Ok(24));
    assert_eq!(b, (8..24).collect::<Vec<u64>>());
    assert_eq!(a, (0..8).chain(24..40).collect::<Vec<u64>>());
}

/// WN4: a level binding goes to the back as it is reported; when the ready set shrinks between two rounds, the call ends at the binding it reported
/// already, not reporting it again.
#[test]
fn a_later_round_stops_at_a_binding_the_call_reported() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    const BIT: u32 = 1 << 24;
    for key in 0..9u64 {
        let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        port_bind_in(&mut reg.cx(), &t, port, ev, u64::from(BIT), key, &mut jobs).unwrap();
        object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    }
    let mut seen = Vec::new();
    let got = hot::poll_rounds(64, |done, want, round| {
        if done > 0 {
            // (another thread: the ninth goes before the call reaches it)
            port_unbind_in(&mut reg.cx(), &t, port, 8, &mut jobs).unwrap();
        }
        let mut ans = Answer::new();
        ans.fit(reg.cx().shared()).unwrap();
        let mut v = view(&reg.reg, &mut ans);
        hot::port_poll(
            &mut v,
            &t,
            port,
            (want, true),
            round,
            &mut jobs,
            |items, _| {
                seen.extend(keys_of(items));
                Ok(())
            },
            ledger,
        )
    });
    assert_eq!(got, Ok(8));
    assert_eq!(seen, (0..8).collect::<Vec<u64>>());
    // the next call reports them again
    let next = port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 64, true).unwrap();
    assert_eq!(keys_of(&next), (0..8).collect::<Vec<u64>>());
}

fn keys_of(items: &[PortItem]) -> Vec<u64> {
    items
        .iter()
        .map(|i| match i {
            PortItem::User { key, .. } => *key,
            PortItem::Signal { key, .. } => *key,
        })
        .collect()
}

#[test]
fn socket_bytes_move_in_and_a_failed_copy_takes_nothing() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut ans = Answer::new();
    let mut v = view(&reg.reg, &mut ans);
    assert_eq!(
        hot::socket_write(&mut v, &t, a, (6, 0), &mut SliceFill(b"abcdef"), &mut jobs),
        Ok(6)
    );
    assert_eq!(
        hot::socket_read(&mut v, &t, b, 4, &mut jobs, |_| Err(Status::InvalidArgs)),
        Err(HotError::Status(Status::InvalidArgs))
    );
    let mut got = Vec::new();
    assert_eq!(
        hot::socket_read(&mut v, &t, b, 4, &mut jobs, |c| {
            for s in c.slices() {
                got.extend_from_slice(s);
            }
            Ok(())
        }),
        Ok(4)
    );
    assert_eq!(got, b"abcd", "the failed copy took nothing");
    // (the buffer holds bytes and has no room made beyond them: a hot write that does not fit goes to the full path)
    let r = hot::socket_write(
        &mut v,
        &t,
        a,
        (4096, 0),
        &mut SliceFill(&[1; 4096]),
        &mut jobs,
    );
    assert!(
        matches!(r, Ok(_) | Err(HotError::Full(Full::SocketRoom))),
        "{r:?}"
    );
}

/// The caller of `channel_call` (its thread) in the observer tests.
const CALLER: u64 = 7;

/// A call's first request on the end `end`, by the full path (which makes the room of the end's call map: the hot path never allocates under a lock): the
/// call's reply id. Its wait is registered in the take that queues the request (`rec` is the caller's observer record).
fn start_call(
    reg: &mut kcore::ipc::KOwned,
    t: &mut HandleTable,
    jobs: &mut Jobs,
    end: Handle,
    call_no: u64,
) -> u64 {
    let rec = reg.cx().obs_rec_of(CALLER).unwrap();
    let via = kcore::observe::Via {
        table: t.id(),
        handle: end.0,
    };
    channel_write_from(
        &mut reg.cx(),
        t,
        end,
        b"first",
        &[],
        jobs,
        Some(kcore::observe::CallStart {
            tid: CALLER,
            call_no,
            rec: Some(rec),
            via,
        }),
    )
    .unwrap()
}

/// The server's end of a call: read the request, which is a call's (the tag it carries names the caller and its call number).
fn server_reads(
    reg: &kcore::object::Registry<KObj>,
    t: &HandleTable,
    jobs: &mut Jobs,
    server: Handle,
) -> (Vec<u8>, Option<CallTag>) {
    let mut ans = Answer::new();
    let mut lent = None;
    let mut v = view(reg, &mut ans);
    let held = hot::read_begin(&mut v, t, server, None, (64, 0), usize::MAX).unwrap();
    let got = held.commit(&mut v, jobs, &mut |c| lent = Some(c));
    (got.data, lent)
}

/// CALL2: a reply is staged in its call's record (`hot::channel_reply`, by the id the server's read returned) and wakes the call; the caller reads it from the
/// record by its id, and the caller's own queue never holds it. A copy that fails ends the call and drops the reply (no resume until CALL3); the abort wakes nobody. Mutations:
/// the reply queued as a message too fails the last assert; `HeldRead::abort` without its settle fails the wake assert.
#[test]
fn a_reply_is_staged_in_its_calls_record_and_an_aborted_read_puts_it_back() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let id = start_call(&mut reg, &mut t, &mut jobs, a, 40);
    let (req, lent) = server_reads(&reg.reg, &t, &mut jobs, b);
    assert_eq!(req, b"first");
    let tag = lent.expect("a call's request carries its caller");
    assert_eq!((tag.tid, tag.call_no, tag.id), (CALLER, 40, id));
    assert!(
        reg.cx().obs_call_waits(t.get(a).unwrap().obj, id),
        "the call's wait is registered"
    );
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_reply(
            &mut v,
            &mut t,
            b,
            id,
            (b"reply".to_vec(), hot::WriteRoom::new(0).unwrap()),
            &[],
            &mut jobs,
            &mut |_, _| {},
        )
        .unwrap();
    }
    assert!(
        ans.threads().iter().any(|&x| x == CALLER),
        "the reply woke the call"
    );
    // the caller's first read of it fails to copy: the reply goes back to the record, and the call is woken to read it
    let held = {
        let mut v = view(&reg.reg, &mut ans);
        hot::read_begin(&mut v, &t, a, Some(id), (64, 0), usize::MAX).unwrap()
    };
    assert_eq!(held.data(), b"reply");
    {
        let mut v = view(&reg.reg, &mut ans);
        assert_eq!(
            hot::read_begin(&mut v, &t, a, Some(id), (64, 0), usize::MAX).err(),
            Some(HotError::Status(Status::ShouldWait)),
            "a reply held by a read is not taken twice"
        );
    }
    let mut ans2 = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans2);
        held.abort(&mut v);
    }
    // (the caller is the one reader of its reply and is awake: nobody is left to wake)
    assert!(ans2.threads().is_empty(), "the abort woke nobody");
    let got = {
        let mut v = view(&reg.reg, &mut ans);
        hot::read_begin(&mut v, &t, a, Some(id), (64, 0), usize::MAX).unwrap()
    };
    assert_eq!(got.data(), b"reply");
    {
        let mut v = view(&reg.reg, &mut ans);
        let _ = got.commit(&mut v, &mut jobs, &mut |_| {});
    }
    // (the reply never entered the caller's queue; a second reply to the answered call is refused)
    assert_eq!(
        channel_read_in(&mut reg.cx(), &mut t, a, 64, 0, &mut jobs).err(),
        Some(ReadError::Status(Status::ShouldWait)),
        "the caller's queue holds no reply"
    );
    {
        let mut v = view(&reg.reg, &mut ans);
        assert!(matches!(
            hot::channel_reply(
                &mut v,
                &mut t,
                b,
                id,
                (b"again".to_vec(), hot::WriteRoom::new(0).unwrap()),
                &[],
                &mut jobs,
                &mut |_, _| {},
            ),
            Err(HotError::Status(Status::CallerGone))
        ));
    }
    let end = t.get(a).unwrap().obj;
    {
        let mut c = reg.cx();
        call_end(&mut c.view(), end, id, &mut jobs);
    }
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// OSP4 part 3, review M5: while another read holds the only message of an end whose peer is closed, a read is told SHOULD_WAIT, not PEER_CLOSED (the
/// message may come back: a reader told PEER_CLOSED would close its end and destroy it); the holder's abort makes the end READABLE again (its waiters and
/// EDGE bindings are told) and the message is read. Mutation: `read_pick` answering PEER_CLOSED with a held message queued fails the first assert.
#[test]
fn a_read_of_a_closed_peers_end_while_another_holds_its_message_should_wait() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"last".to_vec(), &[], &mut jobs).unwrap();
    }
    t.close(&mut reg.cx(), a).unwrap();
    let held = {
        let mut v = view(&reg.reg, &mut ans);
        hot::read_begin(&mut v, &t, b, None, (64, 0), usize::MAX).unwrap()
    };
    {
        let mut v = view(&reg.reg, &mut ans);
        assert_eq!(
            hot::read_begin(&mut v, &t, b, None, (64, 0), usize::MAX).err(),
            Some(HotError::Status(Status::ShouldWait)),
            "a read was told PEER_CLOSED while the end's last message may still come back"
        );
    }
    {
        let mut v = view(&reg.reg, &mut ans);
        held.abort(&mut v);
    }
    let end = t.get(b).unwrap().obj;
    assert_ne!(
        reg.cx().stored_signals(end).unwrap_or(0) & abi::signals::READABLE,
        0,
        "the end is READABLE again"
    );
    let got = channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).unwrap();
    assert_eq!(got.data, b"last");
    assert_eq!(
        channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).err(),
        Some(ReadError::Status(Status::PeerClosed))
    );
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// What a one-section read of `end` (a buffer of four handles) takes, with the reader's table `t`.
fn once_read(
    reg: &kcore::object::Registry<KObj>,
    ans: &mut Answer,
    t: &mut HandleTable,
    end: Handle,
    jobs: &mut Jobs,
    read: &mut hot::OnceRead,
) -> Result<(), HotError> {
    let ask = hot::OnceAsk {
        reply: None,
        max: (64, 4),
        calls_only: false,
    };
    let mut v = view(reg, ans);
    let at = hot::once_end(&v, t, end)?;
    let table = hot::once_wants_table(&v, at, ask.max.1).then_some(t);
    hot::read_once(&mut v, table, at, &ask, jobs, read)
}

/// CALL2: a request read **in one section** (the hot read's usual path) marks its call read just as the held read does: the reply is accepted. A request whose read
/// was undone (the copy failed: `OnceRead::restore`) is unread again: a reply is CALLER_GONE until it is read afresh. Mutation: no `mark_read` in the one-section take
/// fails the first reply.
#[test]
fn a_request_read_in_one_section_is_read_and_a_restored_one_is_not() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let id = start_call(&mut reg, &mut t, &mut jobs, a, 41);
    let reply = |reg: &mut kcore::ipc::KOwned, t: &mut HandleTable, jobs: &mut Jobs| {
        let mut ans = Answer::new();
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_reply(
            &mut v,
            t,
            b,
            id,
            (b"r".to_vec(), hot::WriteRoom::new(0).unwrap()),
            &[],
            jobs,
            &mut |_, _| {},
        )
    };
    let mut ans = Answer::new();
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    assert_eq!(read.data(), b"first");
    {
        let mut v = view(&reg.reg, &mut ans);
        read.restore(&mut v, Some(&mut t), &mut jobs);
    }
    assert_eq!(
        reply(&mut reg, &mut t, &mut jobs).err(),
        Some(HotError::Status(Status::CallerGone)),
        "a request put back is unread: no reply yet"
    );
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    {
        let mut v = view(&reg.reg, &mut ans);
        let got = read.done(&mut v, None, &mut jobs);
        assert_eq!(got.lent.map(|c| c.id), Some(id));
    }
    reply(&mut reg, &mut t, &mut jobs)
        .expect("the call was read in one section: the reply is accepted");
}

/// CALL2 (review): the caller's one-section read of its call's reply locks its own end alone, so it changes no signal word: the stored word of the end follows its
/// state still (`obs_audit`), the reply is delivered, and one put back (`restore`) is staged again, to be read afresh. Mutation: `changed` true for a reply's read fails
/// the audit.
#[test]
fn a_reply_read_in_one_section_leaves_the_stored_word_and_a_restored_one_is_staged() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let id = start_call(&mut reg, &mut t, &mut jobs, a, 51);
    let _ = channel_read_in(&mut reg.cx(), &mut t, b, 64, 4, &mut jobs).unwrap();
    channel_reply_in(
        &mut reg.cx(),
        &mut t,
        b,
        id,
        b"reply",
        &[],
        &mut jobs,
        &mut |_, _| {},
    )
    .unwrap();
    let mut ans = Answer::new();
    let ask = hot::OnceAsk {
        reply: Some(id),
        max: (64, 4),
        calls_only: false,
    };
    for keep in [false, true] {
        let mut read = hot::OnceRead::new();
        let mut v = view(&reg.reg, &mut ans);
        let at = hot::once_end(&v, &t, a).unwrap();
        hot::read_once(&mut v, None, at, &ask, &mut jobs, &mut read).unwrap();
        assert_eq!(read.data(), b"reply");
        if keep {
            let _ = read.done(&mut v, None, &mut jobs);
        } else {
            read.restore(&mut v, None, &mut jobs);
        }
        reg.cx().obs_audit().unwrap();
    }
}

/// IPF1: while a one-section read has the last message of a closed peer's end out, a second read is not told PEER_CLOSED; its handles are named by no
/// value, so no other thread can close one; a failed copy puts the message back, readable, with every handle. Mutation:
/// `fault-lent-peer-closed` fails the second read's assert.
#[test]
fn a_message_out_with_a_one_section_read_is_not_the_end_of_the_stream() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev_obj = t.get(ev).unwrap().obj;
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"last".to_vec(), &[ev], &mut jobs).unwrap();
    }
    t.close(&mut reg.cx(), a).unwrap();
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    assert!(read.take_held().is_none(), "taken whole, with its handle");
    let hidden = read.handles()[0];
    assert_eq!(t.close(&mut reg.cx(), hidden), Err(Status::BadHandle));
    let mut second = hot::OnceRead::new();
    assert_eq!(
        once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut second),
        Err(HotError::Status(Status::ShouldWait)),
        "a read was told PEER_CLOSED while the end's last message may still come back"
    );
    {
        let mut v = view(&reg.reg, &mut ans);
        read.restore(&mut v, Some(&mut t), &mut jobs);
    }
    let end = t.get(b).unwrap().obj;
    assert_ne!(
        reg.cx().stored_signals(end).unwrap_or(0) & abi::signals::READABLE,
        0,
        "the end is READABLE again"
    );
    let got = channel_read_in(&mut reg.cx(), &mut t, b, 64, 4, &mut jobs).unwrap();
    assert_eq!(got.data, b"last");
    assert_eq!(t.get(got.handles[0]).unwrap().obj, ev_obj);
    assert_eq!(
        channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).err(),
        Some(ReadError::Status(Status::PeerClosed))
    );
    assert!(ans.is_empty(), "nothing was left for the full path");
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// IPF1 (review L1): a reader turned away for a lent message is told of the end of the stream when that read succeeds: an EDGE binding of
/// PEER_CLOSED fires again.
#[test]
fn a_reader_turned_away_is_told_the_stream_ended_when_the_copy_succeeds() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    port_bind_flags_in(
        &mut reg.cx(),
        &t,
        port,
        b,
        u64::from(abi::signals::READABLE | abi::signals::PEER_CLOSED),
        1,
        abi::port_flags::EDGE,
        &mut jobs,
    )
    .unwrap();
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"last".to_vec(), &[], &mut jobs).unwrap();
    }
    t.close(&mut reg.cx(), a).unwrap();
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    // (the packets of the write and the close are taken: the binding is quiet)
    while port_poll_in(&mut reg.cx(), &t, port, &mut jobs)
        .unwrap()
        .is_some()
    {}
    let mut second = hot::OnceRead::new();
    assert_eq!(
        once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut second),
        Err(HotError::Status(Status::ShouldWait))
    );
    {
        let mut v = view(&reg.reg, &mut ans);
        read.done(&mut v, None, &mut jobs);
    }
    assert!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs)
            .unwrap()
            .is_some(),
        "the binding did not fire again for the end of the stream"
    );
    assert_eq!(
        channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).err(),
        Some(ReadError::Status(Status::PeerClosed))
    );
}

/// IPF1: the place of a message out with a one-section read is kept. A queue at its capacity refuses a hot write meanwhile (the full path makes room
/// for both), and the put back allocates nothing and loses nothing, in order. Mutation: `fault-lent-no-room` fails the hot write's assert.
#[test]
fn a_message_out_with_a_one_section_read_keeps_its_place_in_the_queue() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let mut ans = Answer::new();
    channel_write_in(&mut reg.cx(), &mut t, a, &[0], &[], &mut jobs).unwrap();
    let mut n = 1u8;
    loop {
        let mut v = view(&reg.reg, &mut ans);
        match hot::channel_write(&mut v, &mut t, a, vec![n], &[], &mut jobs) {
            Ok(()) => n += 1,
            Err(e) => {
                assert_eq!(e, HotError::Full(Full::QueueRoom));
                break;
            }
        }
    }
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    {
        let mut v = view(&reg.reg, &mut ans);
        assert_eq!(
            hot::channel_write(&mut v, &mut t, a, vec![n], &[], &mut jobs),
            Err(HotError::Full(Full::QueueRoom)),
            "a write took the place of the message out with a read"
        );
    }
    channel_write_in(&mut reg.cx(), &mut t, a, &[n], &[], &mut jobs).unwrap();
    {
        let mut v = view(&reg.reg, &mut ans);
        read.restore(&mut v, None, &mut jobs);
    }
    for want in 0..=n {
        let got = channel_read_in(&mut reg.cx(), &mut t, b, 64, 0, &mut jobs).unwrap();
        assert_eq!(got.data, [want]);
    }
    assert_eq!(reg.cx().queued_bytes_scan(), 0);
}

/// IPF1: the end closed while its message is out: the put back gives the charge back and leaves the message's references to the full path.
#[test]
fn a_message_whose_end_closed_while_it_was_out_goes_with_it() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let live = reg.cx().live();
    let mut ans = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_write(&mut v, &mut t, a, b"gone".to_vec(), &[ev], &mut jobs).unwrap();
    }
    let mut read = hot::OnceRead::new();
    once_read(&reg.reg, &mut ans, &mut t, b, &mut jobs, &mut read).unwrap();
    t.close(&mut reg.cx(), b).unwrap();
    {
        let mut v = view(&reg.reg, &mut ans);
        read.restore(&mut v, Some(&mut t), &mut jobs);
    }
    let left: Vec<_> = ans.release().iter().copied().collect();
    for obj in left {
        reg.cx().release(obj);
    }
    assert_eq!(t.len(), 1, "the writer's end only");
    assert_eq!(reg.cx().live(), live - 2, "the end and the event went");
    assert_eq!(reg.cx().queued_bytes_scan(), 0);
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// A poll (`hot::port_poll`) of `port` whose copy runs `during` on the registry (another thread's calls while the poll copies with no lock held) and
/// then fails.
fn poll_failing_after(
    reg: &mut kcore::ipc::Kobjs<'_>,
    t: &HandleTable,
    jobs: &mut Jobs,
    port: Handle,
    during: impl FnOnce(&mut Kobjs, &HandleTable, &mut Jobs),
) -> Vec<PortItem> {
    let shared = reg.shared().clone();
    let timers = kcore::timer::TimerSet::new();
    let mut ans = Answer::new();
    ans.fit(&shared).unwrap();
    let mut v = View::new(&shared, &timers, &mut ans);
    let mut round = hot::PollRound::EMPTY;
    let mut seen = Vec::new();
    let mut cx = (reg, jobs);
    let r = hot::port_poll(
        &mut v,
        t,
        port,
        (4, true),
        &mut round,
        &mut cx,
        |items, (reg, jobs)| {
            seen = items.to_vec();
            during(reg, t, jobs);
            Err(Status::InvalidArgs)
        },
        |(_, jobs)| *jobs as &mut dyn kcore::job::JobsAt,
    );
    assert_eq!(r, Err(HotError::Status(Status::InvalidArgs)));
    seen
}

/// OSP4 part 3, review M2: a binding the poll reported is unbound by another thread while the poll copies (no lock held) and its slot is handed to a new
/// binding; the copy fails. The put-back must not relink the freed slot (a free slot in the ready list: `poll_head` answers BAD_STATE for ever) nor
/// restore the old binding's state onto the new one (reported though its object never signalled). Mutation: the put-back by slot alone (no check of the
/// binding's object and key) fails the audit or the report.
#[test]
fn a_poll_put_back_skips_a_binding_unbound_during_its_copy() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let port_obj = t.get(port).unwrap().obj;
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let quiet = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    const BIT: u32 = 1 << 24;
    port_bind_in(&mut reg.cx(), &t, port, ev, u64::from(BIT), 5, &mut jobs).unwrap();
    object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    let seen = poll_failing_after(&mut reg.cx(), &t, &mut jobs, port, |reg, t, jobs| {
        // (another thread: the binding goes, and a new one on an object that never signals takes its slot)
        port_unbind_in(reg, t, port, 5, jobs).unwrap();
        port_bind_in(reg, t, port, quiet, u64::from(BIT), 6, jobs).unwrap();
    });
    assert_eq!(seen.len(), 1, "the poll's copy saw the binding");
    port_audit(&reg.reg, port_obj).unwrap();
    let rest = port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true).unwrap();
    assert!(
        rest.is_empty(),
        "the new binding (its object never signalled) or the old one was reported after the put-back: {} items",
        rest.len()
    );
    // (and with the slot left free: the put-back of a freed binding lists nothing)
    port_unbind_in(&mut reg.cx(), &t, port, 6, &mut jobs).unwrap();
    port_bind_in(&mut reg.cx(), &t, port, ev, u64::from(BIT), 7, &mut jobs).unwrap();
    let seen = poll_failing_after(&mut reg.cx(), &t, &mut jobs, port, |reg, t, jobs| {
        port_unbind_in(reg, t, port, 7, jobs).unwrap();
    });
    assert_eq!(seen.len(), 1);
    port_audit(&reg.reg, port_obj).unwrap();
    assert!(
        port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true)
            .unwrap()
            .is_empty()
    );
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// OSP4 part 3, re-review B4: an EDGE binding the poll reported (its pending edge taken) is unbound while the poll copies and bound again **with the same
/// object and key**, landing in the same slot, after the signal dropped (so the new binding has no edge pending); the copy fails. The put-back must not
/// give the new binding the old one's pending edge (it would be reported for an edge that came before it was made). Mutation: the put-back without the
/// slot generation check (object and key alone) reports the new binding.
#[test]
fn a_poll_put_back_skips_a_binding_bound_again_with_the_same_key_during_its_copy() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let port_obj = t.get(port).unwrap().obj;
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    const BIT: u32 = 1 << 24;
    let edge = abi::port_flags::EDGE;
    port_bind_flags_in(
        &mut reg.cx(),
        &t,
        port,
        ev,
        u64::from(BIT),
        5,
        edge,
        &mut jobs,
    )
    .unwrap();
    object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    let seen = poll_failing_after(&mut reg.cx(), &t, &mut jobs, port, |reg, t, jobs| {
        // (another thread: the signal drops, the binding goes and the same object and key are bound again, into the slot just freed)
        object_signal(reg, t, ev, BIT, 0).unwrap();
        port_unbind_in(reg, t, port, 5, jobs).unwrap();
        port_bind_flags_in(reg, t, port, ev, u64::from(BIT), 5, edge, jobs).unwrap();
    });
    assert_eq!(seen.len(), 1, "the poll's copy saw the binding");
    port_audit(&reg.reg, port_obj).unwrap();
    assert!(
        port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true)
            .unwrap()
            .is_empty(),
        "B4: the new binding was given the old one's edge by the put-back"
    );
    // (an edge after the new binding was made is reported)
    object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    assert_eq!(
        port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true)
            .unwrap()
            .len(),
        1
    );
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// OSP4 part 3, review M2: a level binding whose object's signals dropped while the poll copied is not put back on the ready list for them.
#[test]
fn a_poll_put_back_lists_a_binding_by_its_signals_now() {
    let (mut reg, mut t, mut jobs) = world();
    let port = port_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    const BIT: u32 = 1 << 24;
    port_bind_in(&mut reg.cx(), &t, port, ev, u64::from(BIT), 5, &mut jobs).unwrap();
    object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    let seen = poll_failing_after(&mut reg.cx(), &t, &mut jobs, port, |reg, t, _| {
        object_signal(reg, t, ev, BIT, 0).unwrap();
    });
    assert_eq!(seen.len(), 1);
    assert!(
        port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true)
            .unwrap()
            .is_empty(),
        "a level binding whose signal dropped was put back ready"
    );
    // (it is reported again when the signal comes back)
    object_signal(&mut reg.cx(), &t, ev, 0, BIT).unwrap();
    assert_eq!(
        port_poll_many_in(&mut reg.cx(), &t, port, &mut jobs, 8, true)
            .unwrap()
            .len(),
        1
    );
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// OSP4 part 3 (review test gap), CALL2: `hot::channel_call` queues the request, makes the call's record on the caller's own end and registers its wait **in
/// one take** of the pair's locks (`Answer::call`, `register_call_in`): it answers the reply id and "registered", the request is on the server's end with the
/// caller's tag and that id, and the server's reply by the id (which can only follow the request) wakes the caller, whose read by the id finds it. Mutation: the
/// registration left out of the take (`Answer::call` not handed to it) answers "not registered" and the reply wakes nobody.
#[test]
fn a_hot_call_queues_its_request_and_registers_its_wait_in_one_take() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let rec = reg.cx().obs_rec_of(CALLER).unwrap();
    let (a, b) = floored_pair(&mut reg, &mut t, &mut jobs);
    let end = t.get(a).unwrap().obj;
    // (the call's entry in its end's map needs room, made by the full path's first call on the end: this one, which then ends)
    let first = start_call(&mut reg, &mut t, &mut jobs, a, 40);
    let _ = server_reads(&reg.reg, &t, &mut jobs, b);
    {
        let mut c = reg.cx();
        call_end(&mut c.view(), end, first, &mut jobs);
    }
    let mut ans = Answer::new();
    let (id, registered, at) = {
        let mut v = view(&reg.reg, &mut ans);
        hot::channel_call(
            &mut v,
            &mut t,
            a,
            (b"ask".to_vec(), hot::WriteRoom::new(0).unwrap()),
            &[],
            &mut jobs,
            (CALLER, 41),
            rec,
        )
        .unwrap()
    };
    assert!(
        registered,
        "the call's wait was registered in the take that queued its request"
    );
    assert_eq!(at, end);
    assert!(id > first, "ids are never reused");
    // the server reads the request: the caller's tag came with it
    let (req, lent) = server_reads(&reg.reg, &t, &mut jobs, b);
    assert_eq!(req, b"ask");
    let tag = lent.expect("the request carries its caller (DC1)");
    assert_eq!(
        (tag.tid, tag.call_no, tag.id),
        (CALLER, 41, id),
        "the request carries its caller, call number and reply id"
    );
    let mut ans2 = Answer::new();
    {
        let mut v = view(&reg.reg, &mut ans2);
        hot::channel_reply(
            &mut v,
            &mut t,
            b,
            id,
            (b"reply".to_vec(), hot::WriteRoom::new(0).unwrap()),
            &[],
            &mut jobs,
            &mut |_, _| {},
        )
        .unwrap();
    }
    assert!(
        ans2.threads().iter().any(|&x| x == CALLER),
        "the reply woke the call registered with its request"
    );
    let got = {
        let mut v = view(&reg.reg, &mut ans);
        hot::read_begin(&mut v, &t, a, Some(id), (64, 0), usize::MAX).unwrap()
    };
    assert_eq!(got.data(), b"reply");
    {
        let mut v = view(&reg.reg, &mut ans);
        let _ = got.commit(&mut v, &mut jobs, &mut |_| {});
        call_end(&mut v, end, id, &mut jobs);
    }
    reg.cx().obs_audit().unwrap();
    audit_bound_index(&reg.reg).unwrap();
}

/// OSP4 part 3, review M1 (re-review B2: the kernel's branch, `user::hot::call_wait_reply`, decides by `hot::reply_step`): a read that finds nothing
/// after a registration that said "met" goes to the full path (it would otherwise look again at once, for ever, while another read holds the reply);
/// after a sleep on a registration it registers again. Mutation: dropping the `!registered` arm (SHOULD_WAIT always `Again`) fails the first assert.
#[test]
fn a_reply_wait_that_was_met_and_finds_nothing_goes_to_the_full_path() {
    use kcore::ipc::hot::{reply_step, ReplyStep};
    let sw = HotError::Status(Status::ShouldWait);
    assert_eq!(
        reply_step(&sw, false, false),
        ReplyStep::Cold,
        "M1: met, then nothing to take: the full path"
    );
    assert_eq!(
        reply_step(&sw, false, true),
        ReplyStep::Again,
        "after a sleep: register again"
    );
    assert_eq!(
        reply_step(&sw, true, true),
        ReplyStep::Cold,
        "a read that asked for the full path"
    );
    assert_eq!(
        reply_step(&HotError::Full(Full::NotObserving), false, true),
        ReplyStep::Cold
    );
    assert_eq!(
        reply_step(&HotError::Status(Status::PeerClosed), false, true),
        ReplyStep::Report
    );
    assert_eq!(
        reply_step(
            &HotError::TooSmall {
                bytes: 9,
                handles: 0
            },
            false,
            false
        ),
        ReplyStep::Cold,
        "a copy the caller can mend: the full path keeps the call parked with the reply (CALL3)"
    );
    for s in [Status::InvalidArgs, Status::Quota, Status::NoMemory] {
        assert_eq!(
            reply_step(&HotError::Status(s), false, true),
            ReplyStep::Cold
        );
    }
}

/// A port destroyed (on the hot path, in the kernel) between `port_bind`'s take of the port and the take that joins the bound object's list: the join
/// finds the port gone and names nothing, so the object's list holds no binding of a dead port and its count of watchers does not grow (the review of the
/// fix of red epic gate 47913109180, finding 3).
#[test]
fn a_bind_whose_port_died_meanwhile_joins_no_list() {
    let (mut reg, mut t, mut jobs) = world();
    reg.cx().obs_enable().unwrap();
    let ev = event_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let (ev_obj, port_obj) = (t.get(ev).unwrap().obj, t.get(port).unwrap().obj);
    t.close(&mut reg.cx(), port).unwrap();
    assert!(!reg.cx().is_alive(port_obj), "the port is destroyed");
    reg.cx().bound_reserve(ev_obj).unwrap();
    reg.cx().bound_add(ev_obj, port_obj, 0, |_| true);
    assert_eq!(
        reg.cx().bound_pairs(),
        0,
        "a dead port's binding joined the object's list"
    );
    audit_bound_index(&reg.reg).unwrap();
}
