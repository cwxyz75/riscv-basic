//! Two processes send to one AF_UNIX stream at once, some with rights (SKT8, D36): what the receiver is given must be an order Linux's sends could have made.
//!
//! Linux's `unix_stream_sendmsg` queues a write in pieces of at most one buffer (about 32 KiB and a page), each piece one `skb` queued as a unit, with no lock held between two pieces of
//! one call: **a write is contiguous within a piece, and two writes that overlap in time may come in either order**, but a write that ended before another began comes first. The rights
//! travel with the first piece. This model holds the library's sender ([`unixshim::rights::send`]: the socket's write count read, then one message with the bytes and the rights) and
//! receiver ([`unixshim::rights::recv`]) to exactly that, with the machine reduced to a queue of bytes and a queue of side messages, and **a second sender (and the receiver) running between the
//! sender's two steps**, the window D36 feared: the other's bytes queued after the first's offset was read and before its message is.
//!
//! Every byte of a write is the write's number, so that the delivered stream says which write each byte is of. For every run:
//! * **contiguous**: a write's bytes (at most `SIDE_BYTES_MAX`, all of them travel in the side message) are one run of the delivered stream, none of another's inside it;
//! * **in real time**: if write X ended before write Y began, X's bytes come before Y's;
//! * **rights with their first byte, once**: the receive that gives a write's first byte gives its rights, and no other.
//!
//! The answer to D36 is that these hold: a message queued after another sender's bytes (its offset behind them) is delivered after them, which is an order of two overlapping writes, and the
//! offset only says how many socket bytes come before the message. Mutation (`apart`: the bytes go to the socket and the rights alone after them) is caught by the first two.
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

struct Rt {
    id: u8,
    live: Rc<Cell<i64>>,
}
impl Drop for Rt {
    fn drop(&mut self) {
        self.live.set(self.live.get() - 1);
    }
}

struct Msg {
    data: Vec<u8>,
    rights: Option<Rt>,
    serial: u64,
    /// What reads of a prefix have taken of it already (the kernel's token says so).
    delivered: usize,
}

impl Msg {
    fn token(&self) -> u64 {
        (self.serial << 16) | self.delivered as u64
    }
}

#[derive(Default)]
struct Kernel {
    queue: VecDeque<u8>,
    written: u64,
    read: u64,
    closed: bool,
    side: VecDeque<Msg>,
    next_serial: u64,
    /// What the receiver was given, in order: (byte, the write whose rights came with it, if this is the first byte the rights came with).
    log: Vec<(u8, Option<u8>)>,
    /// The clock: one tick for each step of a send or of a receive.
    tick: u64,
    /// Messages queued with an offset behind the socket's count (another sender's bytes came between the offset's read and the queue): the window.
    late: u64,
}

/// One write: its number (also its bytes), whether it carries rights, its length, and when it began and ended.
#[derive(Clone)]
struct Op {
    id: u8,
    rights: bool,
    len: usize,
    start: u64,
    end: u64,
}

struct World {
    k: RefCell<Kernel>,
    rng: RefCell<Rng>,
    live: Rc<Cell<i64>>,
    ops: RefCell<Vec<Op>>,
    /// Each sender's writes still to make.
    todo: RefCell<[VecDeque<(u8, bool, usize)>; 2]>,
    /// A nested write is running (inside a sender's two steps): no deeper one.
    depth: Cell<u32>,
    /// The mutation: the bytes go to the socket and the rights alone in a message after them.
    apart: bool,
}

struct SendW<'a>(&'a World);
impl SendWire for SendW<'_> {
    type R = Rt;
    fn peer_written(&mut self) -> Result<u64, i32> {
        self.0.chaos();
        let mut k = self.0.k.borrow_mut();
        k.tick += 1;
        Ok(k.written)
    }
    fn queue(&mut self, side: &[u8], rights: Rt) -> Result<(), (i32, Rt)> {
        // (the window: the other sender's whole writes, and the receiver, run between the offset's read and the message's queue)
        self.0.chaos();
        let mut k = self.0.k.borrow_mut();
        k.tick += 1;
        if decode_side_header(&side[..SIDE_HEADER]).map(|(o, _)| o) != Some(k.written) {
            k.late += 1;
        }
        let serial = k.next_serial;
        k.next_serial += 1;
        k.side.push_back(Msg {
            data: side.to_vec(),
            rights: Some(rights),
            serial,
            delivered: 0,
        });
        Ok(())
    }
}

impl World {
    /// Other actors run: the other sender's next write (whole, with its own steps), a receive, or nothing.
    fn chaos(&self) {
        if self.depth.get() > 0 {
            return;
        }
        let pick = self.rng.borrow_mut().below(5);
        self.depth.set(1);
        match pick {
            0 | 1 => {
                let who = self.rng.borrow_mut().below(2) as usize;
                self.write_of(who);
            }
            2 => self.receive(),
            _ => {}
        }
        self.depth.set(0);
    }

    /// The next write of sender `who`, if it has one.
    fn write_of(&self, who: usize) {
        let Some((id, rights, len)) = self.todo.borrow_mut()[who].pop_front() else {
            return;
        };
        let bytes = vec![id; len];
        let start = {
            let mut k = self.k.borrow_mut();
            k.tick += 1;
            k.tick
        };
        if !rights {
            let mut k = self.k.borrow_mut();
            k.queue.extend(bytes.iter().copied());
            k.written += len as u64;
        } else if self.apart {
            let mut k = self.k.borrow_mut();
            k.queue.extend(bytes[1..].iter().copied());
            k.written += len as u64 - 1;
            drop(k);
            self.live.set(self.live.get() + 1);
            let r = Rt {
                id,
                live: self.live.clone(),
            };
            let _ = send(&mut SendW(self), &bytes[..1], r);
        } else {
            self.live.set(self.live.get() + 1);
            let r = Rt {
                id,
                live: self.live.clone(),
            };
            let sent = send(&mut SendW(self), &bytes, r);
            assert_eq!(sent.ok(), Some(len));
        }
        let end = {
            let mut k = self.k.borrow_mut();
            k.tick += 1;
            k.tick
        };
        self.ops.borrow_mut().push(Op {
            id,
            rights,
            len,
            start,
            end,
        });
    }

    /// One receive into a buffer of a random size, its bytes and rights logged.
    fn receive(&self) {
        let room = [1usize, 7, 40, 300][self.rng.borrow_mut().below(4) as usize];
        let mut w = RecvW {
            w: self,
            out: Vec::new(),
            room,
        };
        match recv(&mut w, false) {
            Ok(Got::Data { n, rights }) => {
                assert_eq!(n, w.out.len());
                let mut k = self.k.borrow_mut();
                let first = match rights {
                    Delivered::Taken(r) => Some(r.id),
                    _ => None,
                };
                for (i, b) in w.out.iter().enumerate() {
                    k.log.push((*b, if i == 0 { first } else { None }));
                }
                assert!(first.is_none() || n > 0, "rights with no byte");
            }
            Ok(_) | Err(_) => {}
        }
    }
}

struct RecvW<'a> {
    w: &'a World,
    out: Vec<u8>,
    room: usize,
}
impl RecvWire for RecvW<'_> {
    type R = Rt;
    fn counts(&mut self) -> Result<Counts, i32> {
        let mut k = self.w.k.borrow_mut();
        k.tick += 1;
        Ok(Counts {
            written: k.written,
            read: k.read,
            eof: k.closed,
        })
    }
    fn front(&mut self) -> Result<Front, i32> {
        let k = self.w.k.borrow();
        let Some(m) = k.side.front() else {
            return Ok(Front::None);
        };
        let head = &m.data[..m.data.len().min(SIDE_HEADER)];
        Ok(classify(
            head,
            m.data.len(),
            usize::from(m.rights.is_some()),
            m.delivered > 0,
            m.token(),
        ))
    }
    fn front_bytes(&mut self, token: u64, skip: usize, max: usize) -> Result<Option<Vec<u8>>, i32> {
        let k = self.w.k.borrow();
        match k.side.front() {
            Some(m) if m.token() == token => Ok(Some(
                m.data[skip.min(m.data.len())..]
                    .iter()
                    .copied()
                    .take(max)
                    .collect(),
            )),
            _ => Ok(None),
        }
    }
    fn consume(
        &mut self,
        token: u64,
        upto: usize,
        rights: bool,
    ) -> Result<Option<Option<Rt>>, i32> {
        let mut k = self.w.k.borrow_mut();
        let Some(m) = k.side.front_mut() else {
            return Ok(None);
        };
        if m.token() != token {
            return Ok(None);
        }
        // (a read of a prefix: the first `upto` bytes go, the rights with them if they are due, the rest stays first)
        let n = upto.min(m.data.len());
        m.data.drain(..n);
        m.delivered += n;
        let given = if rights { m.rights.take() } else { None };
        if m.data.is_empty() {
            k.side.pop_front();
        }
        Ok(Some(given))
    }
    fn discard(&mut self, _token: u64, _size: usize, _handles: usize) -> Result<bool, i32> {
        panic!("a message of the model's senders is never junk")
    }
    fn put(&mut self, bytes: &[u8]) -> Result<usize, i32> {
        let n = bytes.len().min(self.room - self.out.len());
        self.out.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn rewind(&mut self, n: usize) {
        let l = self.out.len();
        self.out.truncate(l - n);
    }
    fn room(&self) -> usize {
        self.room - self.out.len()
    }
    fn socket_read(&mut self, max: usize, _peek: bool, upto: u64) -> Result<usize, i32> {
        let mut k = self.w.k.borrow_mut();
        let avail = usize::try_from(upto.saturating_sub(k.read)).unwrap_or(usize::MAX);
        if avail == 0 {
            return Ok(0);
        }
        let n = max
            .min(self.room - self.out.len())
            .min(k.queue.len())
            .min(avail);
        if n == 0 {
            return if k.closed && k.queue.is_empty() {
                Ok(0)
            } else {
                Err(EAGAIN)
            };
        }
        let v: Vec<u8> = k.queue.drain(..n).collect();
        k.read += n as u64;
        self.out.extend_from_slice(&v);
        Ok(n)
    }
}

/// One run: two senders with `per` writes each (a third of them with rights), a receiver running between their steps, and then to the end of the stream. Panics on a violation.
fn run(seed: u64, per: usize, apart: bool) {
    let live = Rc::new(Cell::new(0));
    let w = World {
        k: RefCell::new(Kernel::default()),
        rng: RefCell::new(Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)),
        live: live.clone(),
        ops: RefCell::new(Vec::new()),
        todo: RefCell::new([VecDeque::new(), VecDeque::new()]),
        depth: Cell::new(0),
        apart,
    };
    let mut next_id = 1u8;
    for who in 0..2 {
        for _ in 0..per {
            let (rights, len) = {
                let mut r = w.rng.borrow_mut();
                (r.below(3) == 0, 1 + r.below(30) as usize)
            };
            w.todo.borrow_mut()[who].push_back((next_id, rights, len));
            next_id += 1;
        }
    }
    // the senders, one write at a time each, in random turns (the other's writes also come inside a send, see `chaos`)
    while w.todo.borrow().iter().any(|t| !t.is_empty()) {
        let who = w.rng.borrow_mut().below(2) as usize;
        w.write_of(who);
        w.chaos();
    }
    w.k.borrow_mut().closed = true;
    // the receiver, to the end
    for _ in 0..10_000 {
        let done = {
            let k = w.k.borrow();
            k.queue.is_empty() && k.side.is_empty()
        };
        if done {
            break;
        }
        w.receive();
    }
    let k = w.k.borrow();
    assert!(
        k.queue.is_empty() && k.side.is_empty(),
        "seed {seed}: the stream was read to its end"
    );
    let ops = w.ops.borrow();
    // the writes' bytes, by number: where each one's run is in the log
    let mut first = vec![usize::MAX; 256];
    let mut count = vec![0usize; 256];
    let mut last = vec![0usize; 256];
    for (i, (b, _)) in k.log.iter().enumerate() {
        let b = *b as usize;
        if first[b] == usize::MAX {
            first[b] = i;
        }
        count[b] += 1;
        last[b] = i;
    }
    for op in ops.iter() {
        let b = op.id as usize;
        assert_eq!(
            count[b], op.len,
            "seed {seed}: every byte of write {b} once"
        );
        // contiguous (the write's bytes are all in the side message or all in the socket's one write)
        assert_eq!(
            last[b] - first[b] + 1,
            op.len,
            "seed {seed}: write {b}'s bytes are one run (no other write's inside)"
        );
        if op.rights {
            let given: Vec<usize> = k
                .log
                .iter()
                .enumerate()
                .filter(|(_, (_, r))| *r == Some(op.id))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                given,
                vec![first[b]],
                "seed {seed}: write {b}'s rights come once, with its first byte"
            );
        }
    }
    // real time: a write that ended before another began comes first
    for x in ops.iter() {
        for y in ops.iter() {
            if x.end < y.start {
                assert!(
                    first[x.id as usize] < first[y.id as usize],
                    "seed {seed}: write {} ended before write {} began, and comes after it",
                    x.id,
                    y.id
                );
            }
        }
    }
    drop(k);
    assert_eq!(live.get(), 0, "seed {seed}: no rights left");
}

#[test]
fn two_senders_with_rights_give_the_receiver_an_order_linux_could_have_made() {
    for seed in 1..=4000 {
        run(seed, 6, false);
    }
}

/// The window was met: a message queued after the other sender's bytes (its offset behind them), which is delivered after them.
#[test]
fn the_window_of_d36_is_met_and_harmless() {
    let mut met = 0;
    for seed in 1..=4000u64 {
        let live = Rc::new(Cell::new(0));
        let w = World {
            k: RefCell::new(Kernel::default()),
            rng: RefCell::new(Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)),
            live,
            ops: RefCell::new(Vec::new()),
            todo: RefCell::new([VecDeque::new(), VecDeque::new()]),
            depth: Cell::new(0),
            apart: false,
        };
        w.todo.borrow_mut()[0].push_back((1, true, 10));
        w.todo.borrow_mut()[1].push_back((2, false, 5));
        w.todo.borrow_mut()[1].push_back((3, true, 5));
        while w.todo.borrow().iter().any(|t| !t.is_empty()) {
            let who = w.rng.borrow_mut().below(2) as usize;
            w.write_of(who);
        }
        met += w.k.borrow().late;
    }
    assert!(met > 100, "the window was met ({met})");
}

/// Mutation: the bytes go to the socket and the rights alone after them (the rights are not with their bytes): caught.
#[test]
fn rights_apart_from_their_bytes_are_caught() {
    let caught = std::panic::catch_unwind(|| {
        for seed in 1..=4000 {
            run(seed, 6, true);
        }
    });
    assert!(caught.is_err(), "the check did not notice");
}
