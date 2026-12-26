//! SKT8: `SCM_RIGHTS` over a stream, against a reference. The sender and the receiver of `unixshim::rights` run over a model of the kernel's socket pair and side channel; **every
//! call of the model's is a point where the other actors may run** (the sender queues more bytes and rights; with two readers, the other reader makes a whole call), so the windows
//! between the steps of a receive (1. the counts, 2. the peek of the side channel, 3. the take or 4. the read of the socket) are all exercised, deterministically for a seed.
//!
//! The reference is what the sender did, in order: the stream is the concatenation of its plain writes and of the bytes sent with each set of rights. One reader must see exactly that
//! stream, each set arriving in the call that gives its first byte, at that byte's place, once; two readers (two processes that share the description) split it, each set still
//! arriving once with the front of its bytes. Every set of rights (a counted token) is delivered or dropped: none is left.
//!
//! **Mutation checks** (run by hand when the receiver is changed; the result is in the pull request): reading the side channel's front before the counts (step 2 before step 1) fails
//! `one_reader_sees_the_stream_in_order`; the sender writing the rights apart from their bytes (a socket write, then a side message with one byte) fails `rights_arrive_with_their_bytes`.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use unixshim::errno::*;
use unixshim::rights::*;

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

/// A set of rights: counted while it exists, so that one that is neither delivered nor closed shows.
struct Rt {
    id: u32,
    live: Rc<Cell<i64>>,
}
impl Rt {
    fn new(id: u32, live: &Rc<Cell<i64>>) -> Rt {
        live.set(live.get() + 1);
        Rt {
            id,
            live: live.clone(),
        }
    }
}
impl Drop for Rt {
    fn drop(&mut self) {
        self.live.set(self.live.get() - 1);
    }
}

struct Kernel {
    queue: VecDeque<u8>,
    written: u64,
    read: u64,
    sender_closed: bool,
    side: VecDeque<(Vec<u8>, Rt)>,
    side_cap: usize,
}

struct Set {
    id: u32,
    pos: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Sender {
    expect: Vec<u8>,
    sets: Vec<Set>,
    next_id: u32,
    ops: usize,
    /// `true`: the mutation "rights apart from their bytes".
    apart: bool,
}

#[derive(Default)]
struct Reader {
    held: Option<Held<Rt>>,
    chunks: Vec<(Vec<u8>, Option<u32>)>,
    peeks: usize,
}

struct Shared {
    k: RefCell<Kernel>,
    s: RefCell<Sender>,
    rng: RefCell<Rng>,
    depth: Cell<u32>,
    readers: [RefCell<Reader>; 2],
    two: bool,
    live: Rc<Cell<i64>>,
    max_ops: usize,
}

struct SendW<'a>(&'a Shared);
impl SendWire for SendW<'_> {
    type R = Rt;
    fn peer_written(&mut self) -> Result<u64, i32> {
        Ok(self.0.k.borrow().written)
    }
    fn queue(&mut self, side: &[u8], rights: Rt) -> Result<(), (i32, Rt)> {
        let mut k = self.0.k.borrow_mut();
        if k.side.len() >= k.side_cap {
            return Err((EAGAIN, rights));
        }
        k.side.push_back((side.to_vec(), rights));
        Ok(())
    }
}

impl Shared {
    /// One thing the sender does: a plain write, a write with rights, or (once it has done all) its close.
    fn sender_step(&self) {
        let mut s = self.s.borrow_mut();
        if self.k.borrow().sender_closed {
            return;
        }
        if s.ops >= self.max_ops {
            self.k.borrow_mut().sender_closed = true;
            return;
        }
        s.ops += 1;
        let mut rng = self.rng.borrow_mut();
        let n = 1 + rng.below(48) as usize;
        let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        if rng.below(3) != 0 {
            // a plain write
            let mut k = self.k.borrow_mut();
            k.queue.extend(bytes.iter().copied());
            k.written += n as u64;
            s.expect.extend_from_slice(&bytes);
            return;
        }
        // a write with rights: sometimes more bytes than a small receive has room for
        let more = if rng.below(4) == 0 { 200 } else { 0 };
        let bytes: Vec<u8> = bytes
            .into_iter()
            .chain((0..more).map(|_| rng.next() as u8))
            .collect();
        drop(rng);
        let id = s.next_id;
        let r = Rt::new(id, &self.live);
        if s.apart {
            // (the mutation: the bytes go to the socket, the rights alone in a side message of their own after them)
            let mut k = self.k.borrow_mut();
            k.queue.extend(bytes[1..].iter().copied());
            k.written += bytes.len() as u64 - 1;
            drop(k);
            let mut w = SendW(self);
            match send(&mut w, &bytes[..1], r) {
                Ok(_) => {
                    // (what the program meant: its bytes in order, the set at the first)
                    let pos = s.expect.len();
                    s.expect.extend_from_slice(&bytes);
                    s.sets.push(Set { id, pos, bytes });
                    s.next_id += 1;
                }
                Err((_, r)) => {
                    // (it cannot be taken back: the model gives up on this run's check of the mutation)
                    drop(r);
                }
            }
            return;
        }
        let mut w = SendW(self);
        match send(&mut w, &bytes, r) {
            Ok(n) => {
                assert_eq!(n, bytes.len());
                let pos = s.expect.len();
                s.expect.extend_from_slice(&bytes);
                s.sets.push(Set { id, pos, bytes });
                s.next_id += 1;
            }
            Err((e, r)) => {
                // a full side channel: nothing was sent, and the rights are the caller's to close; the sender tries again later
                assert_eq!(e, EAGAIN);
                drop(r);
                s.ops -= 1;
            }
        }
    }

    /// The other actors run: the sender, and the other reader's whole call.
    fn chaos(&self, who: usize) {
        let mut rng = self.rng.borrow_mut();
        let pick = rng.below(8);
        drop(rng);
        match pick {
            // (a few steps, so that a message and the bytes after it can both come between two calls of a receive)
            0..=2 => {
                for _ in 0..1 + pick {
                    self.sender_step();
                }
            }
            3 if self.two && self.depth.get() == 0 => {
                self.depth.set(1);
                self.read_once(1 - who);
                self.depth.set(0);
            }
            _ => {}
        }
    }

    /// One `recv` by reader `who`, into a buffer of a random size, and what it gave.
    fn read_once(&self, who: usize) -> Option<bool> {
        let (room, peek) = {
            let mut rng = self.rng.borrow_mut();
            let room = [1usize, 3, 16, 64, 512][rng.below(5) as usize];
            (room, rng.below(6) == 0)
        };
        let mut rd = self.readers[who].borrow_mut();
        let before = (self.k.borrow().read, self.k.borrow().side.len());
        let mut w = RecvW {
            sh: self,
            who,
            out: Vec::new(),
            room,
        };
        let got = recv(&mut w, &mut rd.held, peek).expect("recv");
        let out = w.out;
        match got {
            Got::Data { n, rights } => {
                assert_eq!(n, out.len());
                match rights {
                    Delivered::Taken(r) => {
                        assert!(!peek, "a peek takes nothing");
                        rd.chunks.push((out, Some(r.id)));
                    }
                    Delivered::Pending => {
                        assert!(peek);
                        rd.peeks += 1;
                    }
                    Delivered::None => {
                        if !peek {
                            rd.chunks.push((out, None));
                        } else {
                            rd.peeks += 1;
                        }
                    }
                }
                if peek && !self.two {
                    // (a peek leaves the socket's `read` and the side channel as they were, when nothing else could have changed them)
                    let after = (self.k.borrow().read, self.k.borrow().side.len());
                    assert_eq!(before.0, after.0, "a peek took bytes");
                    assert!(after.1 >= before.1, "a peek took a side message");
                }
                Some(true)
            }
            Got::Eof => Some(false),
            Got::Block => None,
        }
    }
}

struct RecvW<'a> {
    sh: &'a Shared,
    who: usize,
    out: Vec<u8>,
    room: usize,
}

impl RecvWire for RecvW<'_> {
    type R = Rt;
    fn counts(&mut self) -> Result<Counts, i32> {
        // (the signals are read first, then the record: the order the library has)
        let eof = self.sh.k.borrow().sender_closed;
        self.sh.chaos(self.who);
        let k = self.sh.k.borrow();
        Ok(Counts {
            written: k.written,
            read: k.read,
            eof,
        })
    }
    fn front(&mut self) -> Result<Front<Rt>, i32> {
        self.sh.chaos(self.who);
        let k = self.sh.k.borrow();
        Ok(k.side.front().map_or(Front::None, |(b, _)| {
            Front::Offset(decode_side_header(b).expect("a side message").0)
        }))
    }
    fn front_bytes(&mut self) -> Result<Vec<u8>, i32> {
        let k = self.sh.k.borrow();
        let (b, _) = k.side.front().expect("a front");
        Ok(decode_side(b).expect("a side message").1.to_vec())
    }
    fn take(&mut self) -> Result<Option<Side<Rt>>, i32> {
        self.sh.chaos(self.who);
        let mut k = self.sh.k.borrow_mut();
        Ok(k.side.pop_front().map(|(b, rights)| {
            let (offset, bytes) = decode_side(&b).expect("a side message");
            Side {
                offset,
                bytes: bytes.to_vec(),
                rights,
            }
        }))
    }
    fn put(&mut self, bytes: &[u8]) -> Result<usize, i32> {
        let n = bytes.len().min(self.room - self.out.len());
        self.out.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn room(&self) -> usize {
        self.room - self.out.len()
    }
    fn socket_read(&mut self, max: usize, peek: bool) -> Result<usize, i32> {
        self.sh.chaos(self.who);
        let mut k = self.sh.k.borrow_mut();
        let n = max.min(self.room - self.out.len()).min(k.queue.len());
        if n == 0 {
            return if k.sender_closed && k.queue.is_empty() {
                Ok(0)
            } else {
                Err(EAGAIN)
            };
        }
        if peek {
            let v: Vec<u8> = k.queue.iter().take(n).copied().collect();
            self.out.extend_from_slice(&v);
        } else {
            let v: Vec<u8> = k.queue.drain(..n).collect();
            k.read += n as u64;
            self.out.extend_from_slice(&v);
        }
        Ok(n)
    }
}

fn world(seed: u64, two: bool, side_cap: usize, max_ops: usize, apart: bool) -> Shared {
    let live = Rc::new(Cell::new(0));
    Shared {
        k: RefCell::new(Kernel {
            queue: VecDeque::new(),
            written: 0,
            read: 0,
            sender_closed: false,
            side: VecDeque::new(),
            side_cap,
        }),
        s: RefCell::new(Sender {
            apart,
            ..Sender::default()
        }),
        rng: RefCell::new(Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)),
        depth: Cell::new(0),
        readers: [
            RefCell::new(Reader::default()),
            RefCell::new(Reader::default()),
        ],
        two,
        live,
        max_ops,
    }
}

/// Run a world to its end: the readers read at random, and the sender goes on between and inside their calls, until the stream is over and both have seen it.
fn run(sh: &Shared) {
    let mut over = [false; 2];
    let mut guard = 0u32;
    while !(over[0] && (over[1] || !sh.two)) {
        guard += 1;
        assert!(guard < 2_000_000, "the run does not end");
        sh.sender_step_maybe();
        let who = if sh.two {
            sh.rng.borrow_mut().below(2) as usize
        } else {
            0
        };
        match sh.read_once(who) {
            Some(false) => {
                if sh.readers[who].borrow().held.is_none() {
                    over[who] = true;
                }
            }
            Some(true) => over[who] = false,
            None => {}
        }
        if !sh.k.borrow().sender_closed {
            over = [false; 2];
        }
    }
}

impl Shared {
    fn sender_step_maybe(&self) {
        let go = self.rng.borrow_mut().below(3) == 0;
        if go {
            self.sender_step();
        }
    }
}

fn check_single(seed: u64, side_cap: usize) {
    check_single_with(seed, side_cap, false)
}

fn check_single_with(seed: u64, side_cap: usize, apart: bool) {
    let sh = world(seed, false, side_cap, 120, apart);
    run(&sh);
    let s = sh.s.borrow();
    let rd = sh.readers[0].borrow();
    // the stream, byte for byte
    let got: Vec<u8> = rd
        .chunks
        .iter()
        .flat_map(|(c, _)| c.iter().copied())
        .collect();
    assert_eq!(got, s.expect, "seed {seed}: the stream");
    // each set arrives once, in the call that gives its first byte, at its place
    let mut at = 0usize;
    let mut seen: Vec<u32> = Vec::new();
    for (chunk, r) in &rd.chunks {
        if let Some(id) = r {
            seen.push(*id);
            let set = s.sets.iter().find(|x| x.id == *id).expect("a set sent");
            assert_eq!(set.pos, at, "seed {seed}: set {id} arrived at its byte");
            assert_eq!(
                chunk[..],
                set.bytes[..chunk.len()],
                "seed {seed}: set {id} with its bytes"
            );
        }
        at += chunk.len();
    }
    let mut want: Vec<u32> = s.sets.iter().map(|x| x.id).collect();
    want.sort();
    seen.sort();
    assert_eq!(seen, want, "seed {seed}: every set once");
    assert!(rd.held.is_none());
    drop(rd);
    drop(s);
    assert_eq!(sh.live.get(), 0, "seed {seed}: no rights left");
}

#[test]
fn one_reader_sees_the_stream_in_order() {
    for seed in 1..=3000 {
        check_single(seed, 3);
    }
    // (a side channel that holds one: the sender is refused for room again and again, and nothing is sent twice)
    for seed in 1..=1000 {
        check_single(seed, 1);
    }
}

#[test]
fn rights_arrive_with_their_bytes() {
    // each set arrives in the call that gives the first byte of what was sent with it (`check_single` says it), also with the least side channel
    for seed in 1..=300 {
        check_single(seed, 2);
    }
}

#[test]
fn a_sender_that_writes_the_rights_apart_from_their_bytes_is_caught() {
    // the mutation check of the sender: the same model, with a sender that writes all but the first byte to the socket and sends the rights with that one
    let caught = std::panic::catch_unwind(|| {
        for seed in 1..=200 {
            check_single_with(seed, 3, true);
        }
    });
    assert!(caught.is_err(), "the check did not notice");
}

#[test]
fn two_readers_split_the_stream_and_every_set_arrives_once() {
    for seed in 1..=3000 {
        let sh = world(seed, true, 3, 120, false);
        run(&sh);
        let s = sh.s.borrow();
        let mut got: Vec<u8> = Vec::new();
        let mut seen: Vec<u32> = Vec::new();
        for r in &sh.readers {
            let r = r.borrow();
            assert!(r.held.is_none(), "seed {seed}: a remnant was left");
            for (chunk, id) in &r.chunks {
                got.extend_from_slice(chunk);
                if let Some(id) = id {
                    seen.push(*id);
                    let set = s.sets.iter().find(|x| x.id == *id).expect("a set sent");
                    assert_eq!(
                        chunk[..],
                        set.bytes[..chunk.len()],
                        "seed {seed}: set {id}'s front"
                    );
                }
            }
        }
        let mut want = s.expect.clone();
        want.sort();
        got.sort();
        assert_eq!(got, want, "seed {seed}: every byte once");
        let mut ids: Vec<u32> = s.sets.iter().map(|x| x.id).collect();
        ids.sort();
        seen.sort();
        assert_eq!(seen, ids, "seed {seed}: every set once");
        drop(s);
        assert_eq!(sh.live.get(), 0, "seed {seed}: no rights left");
    }
}

#[test]
fn a_peek_gives_bytes_and_leaves_the_rights() {
    let mut peeked = 0;
    for seed in 1..=500 {
        let sh = world(seed, false, 3, 80, false);
        run(&sh);
        peeked += sh.readers[0].borrow().peeks;
        assert_eq!(sh.live.get(), 0);
    }
    assert!(peeked > 100, "the peeks happened");
}

// ---------------------------------------------------------------------------------------------------------- control messages

fn cmsg(level: i32, kind: i32, data: &[u8]) -> Vec<u8> {
    let mut v = ((CMSG_HDR + data.len()) as u64).to_ne_bytes().to_vec();
    v.extend_from_slice(&level.to_ne_bytes());
    v.extend_from_slice(&kind.to_ne_bytes());
    v.extend_from_slice(data);
    while !v.len().is_multiple_of(8) {
        v.push(0);
    }
    v
}

fn ints(v: &[i32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}

#[test]
fn control_messages_are_read_as_linux_reads_them() {
    assert_eq!(parse_control(&[]), Ok(vec![]));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[3, 4, 5]))),
        Ok(vec![3, 4, 5])
    );
    // two messages add up
    let mut two = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    two.extend(cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[2, 9])));
    assert_eq!(parse_control(&two), Ok(vec![1, 2, 9]));
    // another level is skipped, a socket-level message that is not rights is refused
    assert_eq!(parse_control(&cmsg(0, 1, &ints(&[1]))), Ok(vec![]));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_CREDENTIALS, &[0; 12])),
        Err(EINVAL)
    );
    assert_eq!(parse_control(&cmsg(SOL_SOCKET, 77, &[])), Err(EINVAL));
    // a length that is short, long or odd
    let mut bad = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    bad[..8].copy_from_slice(&8u64.to_ne_bytes());
    assert_eq!(parse_control(&bad), Err(EINVAL));
    let mut bad = cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&[1]));
    bad[..8].copy_from_slice(&99u64.to_ne_bytes());
    assert_eq!(parse_control(&bad), Err(EINVAL));
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &[1, 2, 3])),
        Err(EINVAL)
    );
    // 253 is the most
    let many: Vec<i32> = (0..253).collect();
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&many)))
            .unwrap()
            .len(),
        253
    );
    let many: Vec<i32> = (0..254).collect();
    assert_eq!(
        parse_control(&cmsg(SOL_SOCKET, SCM_RIGHTS, &ints(&many))),
        Err(EINVAL)
    );
}

#[test]
fn a_receive_installs_as_many_as_the_buffer_holds() {
    let p = plan_control(CMSG_HDR + 12, 3);
    assert_eq!((p.fit, p.truncated), (3, false));
    assert_eq!(p.used, 28);
    let p = plan_control(CMSG_HDR + 8, 3);
    assert_eq!((p.fit, p.truncated, p.used), (2, true, 24));
    // no room for one
    assert_eq!(
        plan_control(CMSG_HDR, 1),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: true
        }
    );
    assert_eq!(
        plan_control(0, 1),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: true
        }
    );
    assert_eq!(
        plan_control(100, 0),
        ControlPlan {
            fit: 0,
            used: 0,
            truncated: false
        }
    );
    // the message written is the one parsed
    let mut buf = [0xffu8; 40];
    write_control(&mut buf, &[7, 8, 9]);
    assert_eq!(parse_control(&buf[..32]), Ok(vec![7, 8, 9]));
    assert_eq!(&buf[28..32], &[0; 4]);
}

#[test]
fn a_side_message_is_read_only_whole_and_of_the_right_version() {
    let mut m = Vec::new();
    encode_side(5, b"abc", &mut m);
    assert_eq!(decode_side(&m), Some((5, &b"abc"[..])));
    assert_eq!(decode_side_header(&m), Some((5, 3)));
    // short, long, empty, too big, another version
    assert_eq!(decode_side(&m[..m.len() - 1]), None);
    let mut long = m.clone();
    long.push(0);
    assert_eq!(decode_side(&long), None);
    let mut empty = Vec::new();
    encode_side(0, b"", &mut empty);
    assert_eq!(decode_side_header(&empty), None);
    let mut big = Vec::new();
    encode_side(0, &vec![0; SIDE_BYTES_MAX + 1], &mut big);
    assert_eq!(decode_side_header(&big), None);
    let mut v = m.clone();
    v[0] = 9;
    assert_eq!(decode_side_header(&v), None);
}

/// A hostile sender queues a well-formed side message whose offset is beyond anything it ever wrote: it is dropped with its rights, the read goes on to the end of the stream (it is not
/// an `EIO`, and not a wait for ever), with the junk in front of other messages too.
#[test]
fn a_message_at_an_offset_never_written_is_dropped_with_its_rights() {
    for (i, off) in [u64::MAX, 1, 1 << 40].into_iter().enumerate() {
        let sh = world(7 + i as u64, false, 3, 0, false);
        {
            let mut k = sh.k.borrow_mut();
            let mut m = Vec::new();
            encode_side(off, b"junk", &mut m);
            let r = Rt::new(900, &sh.live);
            k.side.push_back((m, r));
            k.sender_closed = true;
        }
        run(&sh);
        assert_eq!(sh.live.get(), 0, "its rights were closed");
        assert!(
            sh.readers[0].borrow().chunks.is_empty(),
            "none of its bytes were given"
        );
    }
}
