//! OQ3 (OD464, OD466): the one-queue rule for a stream's rights, `unixshim::streamrights`, against an independent reference. The test keeps its own account of the stream: the position of
//! every byte a sender queued, and the first byte and the end of the span of every set of rights. Whatever a reader is given must agree with it: a set of rights arrives **once**, in
//! the read that takes its first byte, and that read ends at the end of the bytes written with it; none is early, late, lost, doubled or left behind.
//!
//! Two readers here are two callers of one serial model: what the kernel's read claim does when two reads are in flight at once is OQ2's shuttle test, not this one.
//!
//! **Mutation check** (the negative control `fault-rights-early`, in the Makefile's host controls): a read that stops exactly short of a record's first byte delivers the record, which is
//! rights before their byte; it fails `one_reader_sees_the_stream_in_order` (and the two-reader walk).
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use unixshim::errno::*;
use unixshim::rights::CMSG_HDR;
use unixshim::streamrights::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A bundle, counted while it exists, so that one neither delivered nor closed shows.
#[derive(Debug)]
struct Rt {
    id: u32,
    fds: usize,
    dup_ok: bool,
    /// a descriptor of the bundle that cannot be duplicated (the copy has one fewer)
    skip: bool,
    live: Rc<Cell<i64>>,
}
impl Rt {
    fn new(id: u32, fds: usize, dup_ok: bool, live: &Rc<Cell<i64>>) -> Rt {
        live.set(live.get() + 1);
        Rt {
            id,
            fds,
            dup_ok,
            skip: false,
            live: live.clone(),
        }
    }
}
impl Drop for Rt {
    fn drop(&mut self) {
        self.live.set(self.live.get() - 1);
    }
}
impl Bundle for Rt {
    fn descriptors(&self) -> usize {
        self.fds
    }
    fn duplicate(&self) -> Option<(Rt, bool)> {
        self.dup_ok.then(|| {
            let fds = if self.skip { self.fds - 1 } else { self.fds };
            (Rt::new(self.id, fds, self.dup_ok, &self.live), self.skip)
        })
    }
}

type Sock = Model<Rt>;

fn byte(pos: u64) -> u8 {
    (pos.wrapping_mul(2654435761) >> 7) as u8
}

/// The test's account: where each set of rights' bytes are in the stream.
#[derive(Default)]
struct Account {
    queued: u64,
    /// id -> (first byte, end of span)
    spans: HashMap<u32, (u64, u64)>,
    /// id -> the readers that were given it (each set goes to one)
    given: HashMap<u32, Vec<usize>>,
    consumed: u64,
}

/// One receive and everything it must satisfy.
fn receive(
    s: &mut Sock,
    a: &mut Account,
    reader: usize,
    max: usize,
    ask: Ask,
    seen: &mut Vec<u8>,
) -> Result<Got<Rt>, i32> {
    let mut buf = vec![0u8; max];
    let start = a.consumed;
    // what the rule allows: as many bytes as were asked and queued, ended at the span of the first record whose first byte is among them
    let mut expect = max.min((a.queued - start) as usize);
    if let Some((first, span_end)) = a
        .spans
        .values()
        .filter(|(f, _)| *f >= start)
        .min_by_key(|(f, _)| *f)
    {
        if *first < start + expect as u64 {
            expect = expect.min((*span_end - start) as usize);
        }
    }
    let got = recv(s, &mut buf, ask)?;
    assert_eq!(got.n, expect, "a read at {start} of up to {max}");
    for (i, b) in buf[..got.n].iter().enumerate() {
        assert_eq!(
            *b,
            byte(start + i as u64),
            "byte {} of the stream",
            start + i as u64
        );
    }
    let end = start + got.n as u64;
    if let Some((h, _)) = &got.rights {
        let (first, span_end) = a.spans[&h.id];
        assert!(
            first >= start && first < end,
            "rights {} (byte {first}) came with bytes {start}..{end}",
            h.id
        );
        assert!(
            end <= span_end,
            "the read went on past the end of rights {}'s bytes ({end} > {span_end})",
            h.id
        );
        if !ask.peek {
            a.given.entry(h.id).or_default().push(reader);
        }
    }
    // (a read that meets a record's first byte ends at its span, whether or not the caller got the handle)
    for (id, (first, span_end)) in &a.spans {
        if !ask.peek && *first >= start && *first < end {
            assert!(end <= *span_end, "a read took bytes past the span of {id}");
        }
    }
    if !ask.peek {
        a.consumed = end;
        seen.extend_from_slice(&buf[..got.n]);
        // a record whose first byte was taken is gone, delivered or closed: it is never given later
        for (id, (first, _)) in &a.spans {
            if *first >= start && *first < end && ask.wants_handle() {
                assert_eq!(got.rights.as_ref().map(|(h, _)| h.id), Some(*id));
            }
        }
    }
    Ok(got)
}

fn send_some(
    s: &mut Sock,
    a: &mut Account,
    rng: &mut Rng,
    live: &Rc<Cell<i64>>,
    next_id: &mut u32,
    pending_closed: &mut u32,
) {
    let n = 1 + rng.below(40) as usize;
    let with = rng.below(10) < 4;
    let bytes: Vec<u8> = (0..n).map(|i| byte(a.queued + i as u64)).collect();
    let id = *next_id;
    let rights = with.then(|| Rt::new(id, 1 + rng.below(3) as usize, true, live));
    match send(s, &bytes, rights) {
        Ok(took) => {
            assert!(took >= 1 && took <= n);
            if with {
                *next_id += 1;
                a.spans.insert(id, (a.queued, a.queued + took as u64));
            }
            a.queued += took as u64;
            // (a short write: the rest goes as a write with none; the model queue is then full, so it is refused here and the sender would wait. `a_short_write_keeps...` covers the follow-up)
            if took < n {
                let rest: Vec<u8> = (took..n)
                    .map(|i| byte(a.queued + (i - took) as u64))
                    .collect();
                if let Ok(m) = send(s, &rest, None) {
                    a.queued += m as u64;
                }
            }
        }
        Err((e, back)) => {
            assert!(e == EAGAIN, "a refusal is EAGAIN here, not {e}");
            // nothing queued; the sender still holds the handle
            assert_eq!(back.is_some(), with);
            if with {
                *pending_closed += 1;
            }
            drop(back);
        }
    }
}

fn walk(seed: u64, readers: usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
    let live = Rc::new(Cell::new(0i64));
    let mut s: Sock = Model::new(64);
    let mut a = Account::default();
    let mut seen = Vec::new();
    let mut next_id = 1u32;
    let mut refused = 0u32;
    let mut steps = 0;
    while steps < 600 {
        steps += 1;
        if rng.below(2) == 0 {
            send_some(&mut s, &mut a, &mut rng, &live, &mut next_id, &mut refused);
        } else {
            let reader = rng.below(readers as u64) as usize;
            let max = 1 + rng.below(50) as usize;
            // (reader 1 only ever makes plain `read`s: the rights it meets are closed by the kernel, and the other reader's go to it)
            let msg = reader == 0 && rng.below(3) != 0;
            let ask = Ask {
                peek: rng.below(5) == 0,
                waitall: reader == 0 && rng.below(6) == 0,
                ctl_room: msg.then(|| [0usize, 16, 20, 40, 100][rng.below(5) as usize]),
            };
            match receive(&mut s, &mut a, reader, max, ask, &mut seen) {
                Ok(_) | Err(EAGAIN) => {}
                Err(e) => panic!("{e}"),
            }
        }
    }
    s.close();
    let drain = Ask {
        peek: false,
        waitall: false,
        ctl_room: Some(4096),
    };
    while let Ok(g) = receive(&mut s, &mut a, 0, 64, drain, &mut seen) {
        if g.n == 0 {
            break;
        }
    }
    // the whole stream, once and in order
    assert_eq!(seen.len() as u64, a.queued);
    assert_eq!(a.consumed, a.queued);
    // every set of rights asked for was given at most once; those the plain reads dropped were closed by the kernel (not seen here): none is left live
    assert!(
        a.given.values().all(|r| r.len() == 1),
        "a set of rights went to two readers"
    );
    assert_eq!(s.records(), 0);
    assert_eq!(
        live.get(),
        0,
        "a set of rights is neither delivered nor closed"
    );
}

#[test]
fn one_reader_sees_the_stream_in_order() {
    for seed in 0..300 {
        walk(seed, 1);
    }
}

#[test]
fn two_readers_with_different_asks_split_the_stream_and_each_set_of_rights_goes_to_one() {
    for seed in 1000..1300 {
        walk(seed, 2);
    }
}

fn ask_ctl(room: usize) -> Ask {
    Ask {
        peek: false,
        waitall: false,
        ctl_room: Some(room),
    }
}

#[test]
fn a_read_ends_at_the_end_of_the_bytes_sent_with_the_rights_as_linux_does() {
    // Linux: "12", then "3" with a descriptor, then "45": a read of 64 returns "123" with it, the next "45"
    let live = Rc::new(Cell::new(0));
    let mut s: Sock = Model::new(1024);
    send(&mut s, b"12", None).unwrap();
    assert_eq!(
        send(&mut s, b"3", Some(Rt::new(7, 2, true, &live))).unwrap(),
        1
    );
    send(&mut s, b"45", None).unwrap();
    let mut buf = [0u8; 64];
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(&buf[..g.n], b"123");
    let (h, plan) = g.rights.unwrap();
    assert_eq!(
        (h.id, plan.fit, plan.truncated, g.ctrunc, g.delivered),
        (7, 2, false, false, true)
    );
    drop(h);
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(&buf[..g.n], b"45");
    assert!(g.rights.is_none() && !g.delivered);
    assert_eq!(live.get(), 0);
    // a read that stops before the record's first byte does not deliver it, and one that reaches it ends there
    send(&mut s, b"ab", None).unwrap();
    send(&mut s, b"cde", Some(Rt::new(8, 1, true, &live))).unwrap();
    send(&mut s, b"fg", None).unwrap();
    let g = recv(&mut s, &mut buf[..2], ask_ctl(100)).unwrap();
    assert_eq!((g.n, g.rights.is_none()), (2, true));
    let g = recv(&mut s, &mut buf[..2], ask_ctl(100)).unwrap();
    assert_eq!(
        (g.n, g.rights.is_some()),
        (2, true),
        "the first byte of the record"
    );
    drop(g);
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(
        (g.n, g.rights.is_none()),
        (3, true),
        "the rest of the record's span and the bytes after it: the record is gone"
    );
}

#[test]
fn a_short_write_keeps_the_rights_with_the_bytes_taken() {
    let live = Rc::new(Cell::new(0));
    let mut s: Sock = Model::new(3);
    let took = send(&mut s, b"hello", Some(Rt::new(1, 1, true, &live))).unwrap();
    assert_eq!(took, 3);
    assert_eq!(s.records(), 1);
    let mut buf = [0u8; 8];
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!((&buf[..g.n], g.rights.is_some()), (&b"hel"[..], true));
    drop(g);
    // the rest follows with none
    assert_eq!(send(&mut s, b"lo", None).unwrap(), 2);
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!((&buf[..g.n], g.rights.is_none()), (&b"lo"[..], true));
    // rights need a byte, and the handle comes back
    let (e, back) = send(&mut s, b"", Some(Rt::new(2, 1, true, &live))).unwrap_err();
    assert_eq!(e, EINVAL);
    assert!(back.is_some());
    drop(back);
    assert_eq!(live.get(), 0);
}

#[test]
fn a_control_buffer_with_too_little_room_closes_the_descriptors_and_says_ctrunc() {
    let live = Rc::new(Cell::new(0));
    let mut buf = [0u8; 8];
    // (room for the header and `k` descriptors: 16 + 4k; the bundle holds 3)
    for (room, fit, trunc) in [
        (0, 0, true),
        (CMSG_HDR, 0, true),
        (CMSG_HDR + 4, 1, true),
        (CMSG_HDR + 8, 2, true),
        (CMSG_HDR + 12, 3, false),
        (4096, 3, false),
    ] {
        let mut s: Sock = Model::new(64);
        send(&mut s, b"x", Some(Rt::new(1, 3, true, &live))).unwrap();
        let g = recv(&mut s, &mut buf, ask_ctl(room)).unwrap();
        let (h, plan) = g.rights.unwrap();
        assert_eq!(
            (plan.fit, plan.truncated, g.ctrunc),
            (fit, trunc, trunc),
            "room {room}"
        );
        assert!(g.delivered);
        drop(h);
        assert_eq!(live.get(), 0);
    }
    // a read with no control (read, recv) asks for nothing: the kernel closes the rights, and there is no flag word to carry MSG_CTRUNC
    let mut s: Sock = Model::new(64);
    send(&mut s, b"xy", Some(Rt::new(2, 1, true, &live))).unwrap();
    assert_eq!(live.get(), 1);
    let plain = Ask {
        peek: false,
        waitall: false,
        ctl_room: None,
    };
    assert!(!plain.wants_handle());
    let g = recv(&mut s, &mut buf, plain).unwrap();
    assert_eq!(
        (g.n, g.rights.is_none(), g.ctrunc, g.delivered),
        (2, true, false, false)
    );
    assert_eq!((s.records(), live.get()), (0, 0));
}

#[test]
fn a_peek_returns_duplicates_and_moves_nothing_where_the_rights_allow() {
    let live = Rc::new(Cell::new(0));
    let mut s: Sock = Model::new(64);
    send(&mut s, b"ab", None).unwrap();
    send(&mut s, b"cd", Some(Rt::new(5, 2, true, &live))).unwrap();
    send(&mut s, b"ef", Some(Rt::new(6, 1, false, &live))).unwrap();
    let mut buf = [0u8; 16];
    let peek = Ask {
        peek: true,
        waitall: false,
        ctl_room: Some(100),
    };
    // a peek that stops before the record sees none
    let g = recv(&mut s, &mut buf[..2], peek).unwrap();
    assert_eq!((g.n, g.rights.is_none(), g.delivered), (2, true, false));
    // a peek that reaches it returns a duplicate, ends at its span, and the record stays
    let g = recv(&mut s, &mut buf, peek).unwrap();
    assert_eq!(&buf[..g.n], b"abcd");
    let (d, plan) = g.rights.unwrap();
    assert_eq!(
        (d.id, plan.fit, g.ctrunc, g.delivered),
        (5, 2, false, false)
    );
    assert_eq!((s.queued(), s.records(), s.taken()), (6, 2, 0));
    assert_eq!(live.get(), 3, "two queued and the duplicate");
    drop(d);
    // the same peek again gives the same, and the read then takes the original
    let g2 = recv(&mut s, &mut buf, peek).unwrap();
    assert_eq!(g2.n, 4);
    drop(g2);
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(
        (g.n, g.rights.as_ref().map(|r| r.0.id), g.delivered),
        (4, Some(5), true)
    );
    drop(g);
    // a handle that cannot be duplicated: no descriptor, MSG_CTRUNC, and it stays for the read
    let g = recv(&mut s, &mut buf, peek).unwrap();
    assert_eq!(
        (g.n, g.rights.is_none(), g.ctrunc, g.delivered),
        (2, true, true, false)
    );
    assert_eq!((s.records(), s.taken()), (1, 4));
    // a peek with no control cannot say MSG_CTRUNC and asks for nothing
    let quiet = Ask {
        peek: true,
        waitall: false,
        ctl_room: None,
    };
    let g = recv(&mut s, &mut buf, quiet).unwrap();
    assert_eq!((g.n, g.rights.is_none(), g.ctrunc), (2, true, false));
    assert_eq!(s.records(), 1);
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(g.rights.as_ref().map(|r| r.0.id), Some(6));
    drop(g);
    assert_eq!(live.get(), 0);
}

#[test]
fn a_full_ring_refuses_the_write_and_nothing_is_sent() {
    let live = Rc::new(Cell::new(0));
    let mut s: Sock = Model::new(4096);
    for i in 0..RECORDS_MAX {
        send(&mut s, b"x", Some(Rt::new(i as u32, 1, true, &live))).unwrap();
    }
    assert_eq!((s.records(), s.queued()), (RECORDS_MAX, RECORDS_MAX));
    let (e, back) = send(&mut s, b"y", Some(Rt::new(999, 1, true, &live))).unwrap_err();
    assert_eq!(e, EAGAIN);
    assert_eq!(
        back.as_ref().map(|r| r.id),
        Some(999),
        "the descriptors stay the sender's"
    );
    assert_eq!(
        (s.records(), s.queued()),
        (RECORDS_MAX, RECORDS_MAX),
        "no byte of the refused write was queued"
    );
    // a write with no rights is not refused for the ring
    assert_eq!(send(&mut s, b"z", None).unwrap(), 1);
    // one record read makes room: the record, not the ring's wait, is what counts
    let mut buf = [0u8; 1];
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(g.rights.as_ref().map(|r| r.0.id), Some(0));
    drop(g);
    assert_eq!(send(&mut s, b"y", back).unwrap(), 1);
    assert_eq!(s.records(), RECORDS_MAX);
    drop(s);
    assert_eq!(
        live.get(),
        0,
        "records left in a destroyed end are closed with it"
    );
}

#[test]
fn waitall_ends_at_a_read_that_delivered_rights() {
    let live = Rc::new(Cell::new(0));
    let mut s: Sock = Model::new(64);
    send(&mut s, b"ab", None).unwrap();
    let ask = Ask {
        peek: false,
        waitall: true,
        ctl_room: None,
    };
    assert!(
        ask.wants_handle(),
        "a MSG_WAITALL call must learn that rights were delivered"
    );
    let want = 5;
    let mut have = 0;
    let mut buf = [0u8; 8];
    let mut calls = 0;
    loop {
        let g = recv(&mut s, &mut buf[have..], ask).unwrap();
        have += g.n;
        calls += 1;
        if calls == 1 {
            // (the rights and more bytes arrive while the call goes on)
            send(&mut s, b"c", Some(Rt::new(1, 1, true, &live))).unwrap();
            send(&mut s, b"de", None).unwrap();
        }
        // (no control buffer: the descriptors are closed, and no flag is carried)
        assert!(!g.ctrunc);
        if !waitall_continues(have, want, &g, false) {
            break;
        }
    }
    assert_eq!(
        (calls, have, &buf[..have]),
        (2, 3, &b"abc"[..]),
        "the call ends after the read that took the rights, short of 5"
    );
    assert_eq!(live.get(), 0);
    // a peek never goes on; nothing to continue at the end of the stream
    let g = Got::<Rt> {
        n: 2,
        rights: None,
        ctrunc: false,
        delivered: false,
    };
    assert!(waitall_continues(2, 5, &g, false));
    assert!(!waitall_continues(2, 5, &g, true));
    assert!(!waitall_continues(5, 5, &g, false));
    let eof = Got::<Rt> { n: 0, ..g };
    assert!(!waitall_continues(2, 5, &eof, false));
}

#[test]
fn a_streams_hello_carries_one_handle_from_the_one_queue_version() {
    use unixshim::*;
    // the side-channel version still two, and nothing libc builds today changed
    assert_eq!(WIRE_VERSION, 1);
    assert_eq!(HelloKind::Stream.handles(), 2);
    assert_eq!(HelloKind::Stream.handles_at(WIRE_VERSION), 2);
    assert_eq!(HelloKind::Stream.handles_at(HELLO_VERSION_ONE_QUEUE), 1);
    assert_eq!(HelloKind::SeqPacket.handles_at(WIRE_VERSION), 1);
    assert_eq!(HelloKind::SeqPacket.handles_at(HELLO_VERSION_ONE_QUEUE), 1);
    let a = Addr::Path(b"/run/x".to_vec());
    for kind in [HelloKind::Stream, HelloKind::SeqPacket] {
        let b = encode_hello_at(HELLO_VERSION_ONE_QUEUE, kind, &a).unwrap();
        assert_eq!(b[0], HELLO_VERSION_ONE_QUEUE);
        assert_eq!(
            decode_hello_at(HELLO_VERSION_ONE_QUEUE, &b),
            Some((kind, a.clone()))
        );
        // a reader of one version refuses the other's hello
        assert_eq!(decode_hello(&b), None);
        let old = encode_hello(kind, &a).unwrap();
        assert_eq!(old[0], WIRE_VERSION);
        assert_eq!(decode_hello_at(HELLO_VERSION_ONE_QUEUE, &old), None);
        assert_eq!(decode_hello(&old), Some((kind, a.clone())));
        // the layouts differ in the version byte alone
        assert_eq!(b[1..], old[1..]);
    }
}

#[test]
fn a_connected_streams_bundle_record_holds_one_handle_from_the_one_queue_version() {
    use fdbundle::*;
    assert_eq!(VERSION, 2);
    for more in [0u8, UNIX_RECORD] {
        let extra = usize::from(more != 0);
        // role 3, the connected stream: two before, one after
        assert_eq!(unix_role_handles_at(VERSION, 3 | more), Some(2 + extra));
        assert_eq!(
            unix_role_handles_at(VERSION_ONE_QUEUE, 3 | more),
            Some(1 + extra)
        );
        // every other role is as it was, at both versions
        for role in (0u8..16).filter(|r| *r != 3) {
            assert_eq!(
                unix_role_handles_at(VERSION, role | more),
                unix_role_handles(role | more)
            );
            assert_eq!(
                unix_role_handles_at(VERSION_ONE_QUEUE, role | more),
                unix_role_handles(role | more)
            );
        }
    }
    assert_eq!(unix_role_handles(3), Some(2), "what libc builds today");
}

#[test]
fn a_peek_that_skips_a_descriptor_says_ctrunc_and_a_full_table_cuts_the_rights() {
    let live = Rc::new(Cell::new(0));
    let mut buf = [0u8; 8];
    let peek = Ask {
        peek: true,
        waitall: false,
        ctl_room: Some(100),
    };
    // a bundle with one descriptor that cannot be duplicated: the others are returned, and MSG_CTRUNC
    let mut s: Sock = Model::new(64);
    let mut b = Rt::new(1, 3, true, &live);
    b.skip = true;
    send(&mut s, b"x", Some(b)).unwrap();
    let g = recv(&mut s, &mut buf, peek).unwrap();
    let (d, plan) = g.rights.unwrap();
    assert_eq!((d.fds, plan.fit, g.ctrunc, s.records()), (2, 2, true, 1));
    drop(d);
    // the table has no room: the bytes come, the record is dropped (the kernel closes it), MSG_CTRUNC, and the call counts as one that delivered rights
    s.table_full = true;
    let g = recv(&mut s, &mut buf, ask_ctl(100)).unwrap();
    assert_eq!(
        (g.n, g.rights.is_none(), g.ctrunc, g.delivered),
        (1, true, true, true)
    );
    assert_eq!((s.records(), s.taken()), (0, 1));
    assert_eq!(live.get(), 0);
    // a peek in the same state leaves the record
    send(&mut s, b"y", Some(Rt::new(2, 1, true, &live))).unwrap();
    let g = recv(&mut s, &mut buf, peek).unwrap();
    assert_eq!(
        (g.n, g.rights.is_none(), g.ctrunc, g.delivered, s.records()),
        (1, true, true, false, 1)
    );
    // after the end of the writer a write is refused and keeps its handle
    s.close();
    let (e, back) = send(&mut s, b"z", Some(Rt::new(3, 1, true, &live))).unwrap_err();
    assert_eq!((e, back.is_some()), (EPIPE, true));
    drop(back);
    drop(s);
    assert_eq!(live.get(), 0);
}
