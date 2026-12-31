//! IPK3: the vectored socket calls, peeking, and the SOCKET topic, on the host.
//!
//! * a vectored write and a vectored read are the plain calls over the joined bytes, for random splits of the bytes with empty segments (the vector's
//!   cursor, `kcore::iov`, over a fake user memory in which every segment has an address of its own);
//! * a peek then a read return the same bytes; a peek changes nothing (the SOCKET topic, the signals and the end's own state are as they were), so a read
//!   that follows it is told neither SHOULD_WAIT nor to start again; a peek answers as a read would for an empty queue, a peer that is gone, and a read
//!   in progress; a peek returns at most what a read of the same size would;
//! * `written - read` is the bytes queued, at both ends, after every step of a random walk; `written` and `read` are the bytes ever queued and taken;
//! * the record's and the vector's checks.
use abi::limits::SOCKET_IO_MAX;
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::iov::{parse_args, parse_iov, Cursor, Iov};
use kcore::ipc::{self, hot, Quota, WriteFill};
use kcore::job::Jobs;
use kcore::sockbuf::PAGE;

mod common;
use common::{Rng, SEEDS, STEPS};

fn world() -> (ipc::KOwned, HandleTable, Jobs) {
    (
        ipc::KOwned::new(),
        HandleTable::new(kcore::handle::MAX_SLOTS),
        Jobs::new(),
    )
}

/// A fake user memory: the segments of one call, each at an address of its own (a gap between them), as the caller's buffers.
struct Mem {
    base: u64,
    bytes: Vec<u8>,
}

impl Mem {
    fn new() -> Mem {
        Mem {
            base: 0x1000_0000,
            bytes: vec![0; 1 << 20],
        }
    }
    fn at(&self, addr: u64, n: usize) -> Option<&[u8]> {
        let o = addr.checked_sub(self.base)? as usize;
        self.bytes.get(o..o + n)
    }
    fn at_mut(&mut self, addr: u64, n: usize) -> Option<&mut [u8]> {
        let o = addr.checked_sub(self.base)? as usize;
        self.bytes.get_mut(o..o + n)
    }
}

/// `data` cut into segments at random (some empty, some of one byte), laid out in `mem` with a gap after each; the vector that names them.
fn lay_out(rng: &mut Rng, mem: &mut Mem, data: &[u8]) -> Vec<Iov> {
    let mut iov = Vec::new();
    let mut at = 0usize;
    let mut addr = mem.base + 64;
    while at < data.len() || iov.is_empty() || rng.below(3) == 0 {
        let n = match rng.below(5) {
            0 => 0,
            1 => 1,
            _ => rng.below((data.len() - at) as u64 + 1) as usize,
        };
        let n = n.min(data.len() - at);
        mem.at_mut(addr, n)
            .unwrap()
            .copy_from_slice(&data[at..at + n]);
        iov.push(Iov {
            ptr: addr,
            len: n as u64,
        });
        at += n;
        addr += n as u64 + 16;
        if iov.len() > 40 {
            // (the rest in one segment)
            let n = data.len() - at;
            mem.at_mut(addr, n).unwrap().copy_from_slice(&data[at..]);
            iov.push(Iov {
                ptr: addr,
                len: n as u64,
            });
            break;
        }
    }
    iov
}

/// A write's source: the vector's joined bytes in `mem`, copied in the pieces the cursor cuts them into.
struct VecFill<'a> {
    mem: &'a Mem,
    cur: Cursor<'a>,
}

impl WriteFill for VecFill<'_> {
    fn fill(&mut self, at: usize, n: usize, out: &mut Vec<u8>) -> bool {
        let mem = self.mem;
        self.cur
            .gather(at as u64, n, out, |addr, k, out| match mem.at(addr, k) {
                Some(b) => {
                    out.extend_from_slice(b);
                    true
                }
                None => false,
            })
    }
}

fn data_of(rng: &mut Rng, len: usize) -> Vec<u8> {
    (0..len).map(|_| rng.below(256) as u8).collect()
}

/// A read of up to `max` bytes by the claim, with the bytes scattered to the vector `iov` in `mem` (as `socket_readv`'s copy): the count.
fn readv(
    reg: &mut ipc::KOwned,
    t: &HandleTable,
    jobs: &mut Jobs,
    h: abi::Handle,
    iov: &[Iov],
    mem: &mut Mem,
) -> Result<usize, Status> {
    let max: usize = iov.iter().map(|e| e.len as usize).sum();
    let mut cx = reg.cx();
    let mut v = cx.view();
    hot::socket_read(&mut v, t, h, max, jobs, |_, claim| {
        let mut cur = Cursor::new(iov);
        let mut at = 0u64;
        for part in claim.slices() {
            cur.scatter(
                at,
                part,
                |addr, bytes| {
                    mem.at_mut(addr, bytes.len())
                        .ok_or(Status::InvalidArgs)?
                        .copy_from_slice(bytes);
                    Ok(())
                },
                Status::InvalidArgs,
            )?;
            at += part.len() as u64;
        }
        Ok(())
    })
    .map_err(|e| match e {
        ipc::HotError::Status(s) => s,
        other => panic!("{other:?}"),
    })
}

fn info(reg: &ipc::KOwned, t: &HandleTable, h: abi::Handle) -> abi::info::SocketInfo {
    let id = t.get(h).unwrap().obj;
    ipc::socket_info(&reg.reg, id).unwrap()
}

#[test]
fn vectored_calls_equal_the_plain_calls_over_the_joined_bytes() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 1);
        let (mut reg, mut t, mut jobs) = world();
        let (a, b) =
            ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        let (pa, pb) =
            ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        for _ in 0..(STEPS / 20).max(3) {
            let len = match rng.below(4) {
                0 => rng.below(40) as usize,
                1 => rng.below(PAGE as u64 * 2) as usize,
                _ => rng.below(SOCKET_IO_MAX as u64 / 2) as usize,
            };
            let data = data_of(&mut rng, len);
            let mut mem = Mem::new();
            let iov = lay_out(&mut rng, &mut mem, &data);
            // the vectored write, and the plain one
            let n_vec = {
                let mut cx = reg.cx();
                let mut v = cx.view();
                let mut fill = VecFill {
                    mem: &mem,
                    cur: Cursor::new(&iov),
                };
                hot::socket_write(&mut v, &t, a, (len, 0), &mut fill, &mut jobs)
            };
            let n_plain = ipc::socket_write_in(&mut reg.cx(), &t, pa, &data, 0, &mut jobs);
            assert_eq!(
                n_vec.map_err(|e| format!("{e:?}")),
                n_plain.map_err(|e| format!("{e:?}")),
                "seed {seed}: the write's answer"
            );
            // the reads: a vector of random buffers and the plain read of the same size
            let max = rng.below(SOCKET_IO_MAX as u64 + 1) as usize;
            let rdata = vec![0u8; max];
            let mut rmem = Mem::new();
            let riov = lay_out(&mut rng, &mut rmem, &rdata);
            let got_vec = readv(&mut reg, &t, &mut jobs, b, &riov, &mut rmem);
            let got_plain = ipc::socket_read_in(&mut reg.cx(), &t, pb, max, &mut jobs);
            match (got_vec, got_plain) {
                (Ok(n), Ok(plain)) => {
                    assert_eq!(n, plain.len(), "seed {seed}: the read's count");
                    // the vector's joined bytes are what the plain read returned
                    let mut joined = Vec::new();
                    for e in &riov {
                        joined.extend_from_slice(rmem.at(e.ptr, e.len as usize).unwrap());
                    }
                    assert_eq!(&joined[..n], &plain[..], "seed {seed}: the read's bytes");
                }
                (Err(x), Err(y)) => assert_eq!(x, y, "seed {seed}: the read's refusal"),
                (x, y) => panic!("seed {seed}: vector {x:?}, plain {y:?}"),
            }
            assert_eq!(
                info(&reg, &t, b),
                info(&reg, &t, pb),
                "seed {seed}: the same state, the same SOCKET topic"
            );
        }
    }
}

#[test]
fn a_peek_then_a_read_return_the_same_bytes_and_a_peek_changes_nothing() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 7);
        let (mut reg, mut t, mut jobs) = world();
        let (a, b) =
            ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        let mut sent = Vec::new();
        let mut taken = 0usize;
        for _ in 0..(STEPS / 4).max(10) {
            if rng.below(2) == 0 {
                let n = match rng.below(3) {
                    0 => rng.below(100) as usize,
                    1 => rng.below(PAGE as u64 * 3) as usize,
                    _ => rng.below(20000) as usize,
                };
                let data = data_of(&mut rng, n);
                if let Ok(k) = ipc::socket_write_in(&mut reg.cx(), &t, a, &data, 0, &mut jobs) {
                    sent.extend_from_slice(&data[..k]);
                }
            }
            let max = rng.below(30000) as usize;
            // a peek: the end as it was, after
            let before = info(&reg, &t, b);
            let sig_before = ipc::signals_of(&reg.reg, &t, b).unwrap();
            let mut slice = vec![0u8; [1usize, 7, 100, PAGE][rng.below(4) as usize]];
            let mut peeked = Vec::new();
            let r = ipc::socket_peek_copy(&mut reg.cx(), &t, b, max, &mut slice, &mut |s| {
                peeked.extend_from_slice(s);
                Ok(())
            });
            assert_eq!(
                info(&reg, &t, b),
                before,
                "seed {seed}: a peek changes nothing"
            );
            assert_eq!(ipc::signals_of(&reg.reg, &t, b).unwrap(), sig_before);
            assert_eq!(before.written as usize, sent.len());
            assert_eq!(before.read as usize, taken);
            assert_eq!(before.queued, before.written - before.read);
            // the read of the same size returns the same bytes (or the same refusal)
            let got = ipc::socket_read_in(&mut reg.cx(), &t, b, max, &mut jobs);
            match (r, got) {
                (Ok(n), Ok(bytes)) => {
                    assert_eq!(n, peeked.len());
                    assert_eq!(peeked, bytes, "seed {seed}: the peek and the read");
                    assert_eq!(&bytes[..], &sent[taken..taken + bytes.len()]);
                    taken += bytes.len();
                }
                (Err(x), Err(y)) => assert_eq!(x, y, "seed {seed}: the same refusal"),
                (x, y) => panic!("seed {seed}: peek {x:?}, read {y:?}"),
            }
            let after = info(&reg, &t, b);
            assert_eq!(after.queued, after.written - after.read);
            assert_eq!(after.read as usize, taken);
            let peer = info(&reg, &t, a);
            assert_eq!(peer.peer_written, after.written);
            assert_eq!(
                peer.peer_read, after.read,
                "SIOCOUTQ is the writer's own view of the same two"
            );
        }
        reg.cx().obs_audit().unwrap();
    }
}

#[test]
fn a_peek_answers_as_a_read_does_for_nothing_a_closed_peer_and_a_read_in_progress() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) =
        ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let mut slice = vec![0u8; 64];
    let mut peek = |reg: &mut ipc::KOwned, t: &HandleTable, h, max| {
        ipc::socket_peek_copy(&mut reg.cx(), t, h, max, &mut slice, &mut |_| Ok(()))
    };
    assert_eq!(peek(&mut reg, &t, b, 10), Err(Status::ShouldWait));
    assert_eq!(
        peek(&mut reg, &t, b, 0),
        Ok(0),
        "max 0 is fine whatever is queued"
    );
    assert_eq!(
        peek(&mut reg, &t, b, SOCKET_IO_MAX + 1),
        Err(Status::TooBig)
    );
    assert_eq!(
        ipc::socket_write_in(&mut reg.cx(), &t, a, b"hello", 0, &mut jobs),
        Ok(5)
    );
    assert_eq!(peek(&mut reg, &t, b, 3), Ok(3));
    // a read holds the pages out: a peek is told SHOULD_WAIT, as a second read is
    let mut claim = ipc::socket_claim(&mut reg.cx(), &t, b, 10).unwrap();
    assert_eq!(peek(&mut reg, &t, b, 3), Err(Status::ShouldWait));
    assert_eq!(
        ipc::socket_claim(&mut reg.cx(), &t, b, 10).err(),
        Some(Status::ShouldWait)
    );
    ipc::socket_abort(&mut reg.cx(), &mut claim);
    assert_eq!(
        peek(&mut reg, &t, b, 10),
        Ok(5),
        "the read gave the bytes back"
    );
    // the peer shuts down: the bytes queued are still there to peek, then the end of the stream
    ipc::socket_shutdown(&mut reg.cx(), &t, a, abi::socket_shutdown_how::WRITE).unwrap();
    assert_eq!(peek(&mut reg, &t, b, 10), Ok(5));
    assert_eq!(
        ipc::socket_read_in(&mut reg.cx(), &t, b, 10, &mut jobs).unwrap(),
        b"hello"
    );
    assert_eq!(peek(&mut reg, &t, b, 10), Err(Status::PeerClosed));
    let i = info(&reg, &t, b);
    assert_eq!(
        i.shutdown,
        abi::info::socket_shutdown::READ,
        "the peer's write side is shut"
    );
    assert_eq!(
        info(&reg, &t, a).shutdown,
        abi::info::socket_shutdown::WRITE
    );
    // a peer that is gone
    t.close(&mut reg.cx(), a).unwrap();
    assert_eq!(peek(&mut reg, &t, b, 10), Err(Status::PeerClosed));
    let i = info(&reg, &t, b);
    assert_eq!(
        (i.peer_room, i.peer_written, i.peer_read),
        (0, 0, 0),
        "no peer: its figures are 0"
    );
    assert_eq!(i.written, 5);
    assert_eq!(i.read, 5);
}

#[test]
fn the_socket_topic_counts_every_byte_on_the_host() {
    let (mut reg, mut t, mut jobs) = world();
    let (a, b) =
        ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
    let i = info(&reg, &t, b);
    assert_eq!(i.capacity, abi::limits::SOCKET_CAPACITY_DEFAULT as u64);
    assert_eq!(
        i.peer_room,
        abi::limits::SOCKET_CAPACITY_DEFAULT as u64,
        "an empty peer has its whole capacity of room"
    );
    assert_eq!(
        (i.queued, i.written, i.read, i.peer_written, i.peer_read),
        (0, 0, 0, 0, 0)
    );
    let mut total = 0u64;
    for n in [1usize, 4095, 4096, 4097, 20000, 3] {
        let data = vec![9u8; n];
        let k = ipc::socket_write_in(&mut reg.cx(), &t, a, &data, 0, &mut jobs).unwrap();
        total += k as u64;
        let i = info(&reg, &t, b);
        assert_eq!((i.written, i.queued), (total, total));
        let w = info(&reg, &t, a);
        assert_eq!(
            (w.peer_written, w.peer_read),
            (total, 0),
            "the writer's view: SIOCOUTQ is {total}"
        );
    }
    let got = ipc::socket_read_in(&mut reg.cx(), &t, b, 5000, &mut jobs)
        .unwrap()
        .len() as u64;
    let i = info(&reg, &t, b);
    assert_eq!((i.read, i.queued, i.written), (got, total - got, total));
    assert_eq!(info(&reg, &t, a).peer_read, got);
    ipc::socket_set_capacity(&mut reg.cx(), &t, b, 1 << 20, 0).unwrap();
    assert_eq!(info(&reg, &t, b).capacity, 1 << 20);
}

#[test]
fn the_record_and_the_vector_are_checked() {
    let rec = |version: u64, iov: u64, count: u64, flags: u64| {
        let mut b = Vec::new();
        for w in [version, iov, count, flags] {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b
    };
    assert!(parse_args(&rec(1, 0x1000, 3, 0), 32).is_ok());
    assert_eq!(
        parse_args(&rec(1, 0x1000, 3, 0), 31),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        parse_args(&rec(1, 0x1000, 3, 0), 40),
        Err(Status::InvalidArgs),
        "the size is the record's"
    );
    assert_eq!(
        parse_args(&rec(2, 0x1000, 3, 0), 32),
        Err(Status::InvalidArgs),
        "a version the kernel does not know"
    );
    assert!(parse_args(&rec(1, 0x1000, 1024, 0), 32).is_ok());
    assert_eq!(
        parse_args(&rec(1, 0x1000, 1025, 0), 32),
        Err(Status::InvalidArgs),
        "1025 segments are refused before anything moves"
    );
    let ent = |ptr: u64, len: u64| {
        let mut b = Vec::new();
        b.extend_from_slice(&ptr.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
        b
    };
    let mut out = Vec::new();
    let raw: Vec<u8> = [ent(0x1000, 100), ent(0x5000, 0), ent(0x9000, 28)].concat();
    assert_eq!(parse_iov(&raw, SOCKET_IO_MAX, &mut out), Ok(128));
    out.clear();
    let raw: Vec<u8> = [ent(0x1000, SOCKET_IO_MAX as u64), ent(0x5000, 1)].concat();
    assert_eq!(
        parse_iov(&raw, SOCKET_IO_MAX, &mut out),
        Err(Status::TooBig),
        "more than one call moves"
    );
    out.clear();
    let raw: Vec<u8> = ent(u64::MAX - 3, 10);
    assert_eq!(
        parse_iov(&raw, SOCKET_IO_MAX, &mut out),
        Err(Status::InvalidArgs),
        "a buffer past the address space"
    );
}

#[test]
fn the_cursor_finds_pieces_in_order_and_after_a_rewind() {
    let iov = [
        Iov { ptr: 100, len: 5 },
        Iov { ptr: 200, len: 0 },
        Iov { ptr: 300, len: 7 },
    ];
    let mut c = Cursor::new(&iov);
    assert_eq!(c.piece(0, 100), Some((100, 5)));
    assert_eq!(c.piece(3, 100), Some((103, 2)));
    assert_eq!(c.piece(5, 100), Some((300, 7)));
    assert_eq!(c.piece(9, 2), Some((304, 2)));
    assert_eq!(c.piece(12, 1), None);
    assert_eq!(
        c.piece(1, 2),
        Some((101, 2)),
        "a position before the remembered one starts again"
    );
    assert_eq!(Cursor::new(&[]).piece(0, 1), None);
    // every joined byte is in exactly one piece
    let mut c = Cursor::new(&iov);
    let mut seen = Vec::new();
    let mut pos = 0u64;
    while let Some((a, n)) = c.piece(pos, 3) {
        for i in 0..n as u64 {
            seen.push(a + i);
        }
        pos += n as u64;
    }
    assert_eq!(
        seen,
        [100, 101, 102, 103, 104, 300, 301, 302, 303, 304, 305, 306]
    );
}

#[test]
fn written_less_read_is_what_is_queued_in_a_random_walk() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 99);
        let (mut reg, mut t, mut jobs) = world();
        let (a, b) =
            ipc::socket_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        for _ in 0..STEPS {
            let (w, r) = if rng.below(2) == 0 { (a, b) } else { (b, a) };
            match rng.below(4) {
                0 | 1 => {
                    let n = rng.below(9000) as usize;
                    let _ = ipc::socket_write_in(
                        &mut reg.cx(),
                        &t,
                        w,
                        &vec![1; n],
                        rng.below(2),
                        &mut jobs,
                    );
                }
                2 => {
                    let _ = ipc::socket_read_in(
                        &mut reg.cx(),
                        &t,
                        r,
                        rng.below(9000) as usize,
                        &mut jobs,
                    );
                }
                _ => {
                    let mut s = vec![0u8; PAGE];
                    let _ = ipc::socket_peek_copy(
                        &mut reg.cx(),
                        &t,
                        r,
                        rng.below(9000) as usize,
                        &mut s,
                        &mut |_| Ok(()),
                    );
                }
            }
            for h in [a, b] {
                let i = info(&reg, &t, h);
                assert_eq!(i.queued, i.written - i.read, "seed {seed}");
                let p = info(&reg, &t, if h == a { b } else { a });
                assert_eq!((i.peer_written, i.peer_read), (p.written, p.read));
            }
        }
    }
}
