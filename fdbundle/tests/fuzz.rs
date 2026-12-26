//! Damaged bundles (DSC2): flip, cut, duplicate and reorder the bytes of good messages, change the handle lists, and read them. Never a panic,
//! and every handle is either handed to the consumer in an accepted record or closed, exactly once (a counting fake).

use fdbundle::*;
use std::collections::BTreeMap;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn good(rng: &mut Rng) -> (Vec<Message>, u64) {
    let mut w = Writer::new();
    let mut h = 1u64;
    let mut take = |n: usize| -> Vec<u64> {
        (0..n)
            .map(|_| {
                h += 1;
                h
            })
            .collect()
    };
    let mut num = 0u32;
    let records = 5 + rng.below(40);
    for _ in 0..records {
        let n = 1 + rng.below(3);
        let numbers: Vec<u32> = (0..n)
            .map(|_| {
                num += 1 + rng.below(3) as u32;
                num
            })
            .collect();
        // (a consumer that refuses the records with this bit: the books must balance for what it refused too)
        let nb = if rng.below(3) == 0 {
            flags::NONBLOCK
        } else {
            0
        };
        match rng.below(11) {
            0 => w
                .description(
                    flags::FILE_READ | nb,
                    &numbers,
                    &Body::File {
                        off: rng.next(),
                        path: Some(b"/a/b/c"),
                    },
                    &take(1 + rng.below(2)),
                )
                .unwrap(),
            1 => w
                .description(
                    flags::PIPE_PAIR | nb,
                    &numbers,
                    &Body::Pipe { way: Way::Duplex },
                    &take(1),
                )
                .unwrap(),
            2 => w.description(nb, &numbers, &Body::Event, &take(2)).unwrap(),
            3 => w
                .description(nb, &numbers, &Body::Timer { clock: 1 }, &take(1))
                .unwrap(),
            4 => w
                .description(nb, &numbers, &Body::Signal { mask: rng.next() }, &[])
                .unwrap(),
            5 => {
                w.description(0, &numbers, &Body::Epoll, &[]).unwrap();
                w.epoll_regs(
                    numbers[0],
                    &[Reg {
                        fd: 1,
                        events: 1,
                        data: 1,
                    }],
                )
                .unwrap();
            }
            6 => w
                .description(
                    0,
                    &numbers,
                    &Body::Pid {
                        pid: 7,
                        koid: rng.next(),
                    },
                    &take(1),
                )
                .unwrap(),
            7 => w.description(0, &numbers, &Body::Memfd, &take(2)).unwrap(),
            8 => {
                let role = [(3u8, 2usize), (1, 1), (0, 0), (5, 2)][rng.below(4)];
                w.description(
                    nb,
                    &numbers,
                    &Body::Unix {
                        ty: 1,
                        role: role.0,
                        local: b"\x01\x00/s",
                        peer: Some(b"\x01\x00/p"),
                        opts: Default::default(),
                    },
                    &take(role.1),
                )
                .unwrap()
            }
            9 => {
                // (SKT3: a network socket of any kind, with the handles its kind needs and sometimes the shared flags' event)
                let kind = [
                    (fdbundle::SockKind::Stream, 0usize),
                    (fdbundle::SockKind::Datagram, 0),
                    (fdbundle::SockKind::Connection, 2),
                    (fdbundle::SockKind::Listener, 1),
                    (fdbundle::SockKind::Udp, 1),
                ][rng.below(5)];
                let shared = rng.below(2) == 0;
                w.description(
                    nb | if shared { flags::SHARED } else { 0 },
                    &numbers,
                    &Body::Socket(fdbundle::SocketBody {
                        kind: kind.0,
                        rcv_ms: rng.next() & 0xffff,
                        snd_ms: 0,
                        linger: rng.below(3) as u8,
                        linger_secs: rng.below(100) as u32,
                        snd_buf: 4096,
                        rcv_buf: 8192,
                        nodelay: rng.below(2) == 0,
                        bound: Some(([127, 0, 0, 1], 80)),
                    }),
                    &take(kind.1 + usize::from(shared)),
                )
                .unwrap()
            }
            _ => w.cwd(b"/x", take(1)[0]).unwrap(),
        }
    }
    (w.finish().unwrap(), h)
}

/// Read every message with a consumer that sometimes refuses, and check the books: each handle given was handed over or closed once.
fn check(msgs: &[Message], seed: u64, refusals: &mut u64) {
    let mut rng = Rng(seed | 1);
    let mut d = Decoder::new();
    for m in msgs {
        let mut owed: BTreeMap<u64, i32> = BTreeMap::new();
        for &h in &m.handles {
            *owed.entry(h).or_insert(0) += 1;
        }
        let mut handed: Vec<u64> = Vec::new();
        let mut closed: Vec<u64> = Vec::new();
        let refuse = rng.next().is_multiple_of(5);
        d.message(
            &m.bytes,
            &m.handles,
            &mut |e| {
                if refuse && e.flags & flags::NONBLOCK != 0 {
                    *refusals += 1;
                    return Err(());
                }
                handed.extend_from_slice(e.handles);
                // (the shared flags' event is the consumer's too)
                handed.extend(e.event);
                // touch everything the entry offers, as a consumer would
                let _ = e.numbers.iter().count();
                if let Body::EpollRegs { regs, .. } = &e.body {
                    let _ = regs.iter().count();
                }
                Ok(())
            },
            &mut |h| closed.push(h),
        );
        let mut got: BTreeMap<u64, i32> = BTreeMap::new();
        for h in handed.iter().chain(&closed) {
            *got.entry(*h).or_insert(0) += 1;
        }
        assert_eq!(
            owed, got,
            "seed {seed}: handles handed over plus closed are the handles that came"
        );
    }
}

#[test]
fn damaged_bundles_never_panic_and_never_leak_a_handle() {
    let mut refusals = 0u64;
    for seed in 1..=400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut msgs, _) = good(&mut rng);
        check(&msgs, seed, &mut refusals);
        for round in 0..30 {
            let which = rng.below(msgs.len());
            let m = &mut msgs[which];
            match rng.below(8) {
                0 if !m.bytes.is_empty() => {
                    let i = rng.below(m.bytes.len());
                    m.bytes[i] ^= 1 << rng.below(8);
                }
                1 if !m.bytes.is_empty() => {
                    let i = rng.below(m.bytes.len());
                    m.bytes[i] = rng.next() as u8;
                }
                2 => {
                    let n = rng.below(m.bytes.len() + 1);
                    m.bytes.truncate(n);
                }
                3 => {
                    let n = rng.below(m.handles.len() + 1);
                    m.handles.truncate(n);
                }
                4 => m.handles.push(10_000 + round),
                5 if m.bytes.len() > 20 => {
                    // swap two stretches
                    let a = rng.below(m.bytes.len() - 8);
                    let b = rng.below(m.bytes.len() - 8);
                    for k in 0..8 {
                        m.bytes.swap(a + k, b + k);
                    }
                }
                6 => {
                    let extra: Vec<u8> = (0..rng.below(30)).map(|_| rng.next() as u8).collect();
                    m.bytes.extend(extra);
                }
                _ => {
                    // a header made of noise
                    for k in 0..m.bytes.len().min(8) {
                        m.bytes[k] = rng.next() as u8;
                    }
                }
            }
            check(&msgs, seed * 1000 + round, &mut refusals);
        }
    }
    // (the refusing branch is reached: a consumer that never refused would leave the books of refused records unchecked)
    assert!(refusals > 1000, "only {refusals} refusals");
}

#[test]
fn random_bytes_and_handles_never_panic() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for round in 0..3000u64 {
        let mut bytes: Vec<u8> = (0..rng.below(300)).map(|_| rng.next() as u8).collect();
        // (a header that is right half the time, so the records are reached)
        if bytes.len() >= 8 && rng.below(2) == 0 {
            bytes[0..2].copy_from_slice(&VERSION.to_le_bytes());
            bytes[2..4].copy_from_slice(&0u16.to_le_bytes());
            bytes[4..8].copy_from_slice(&(rng.below(6) as u32).to_le_bytes());
        }
        let handles: Vec<u64> = (0..rng.below(8)).map(|i| 50 + i as u64).collect();
        check(&[Message { bytes, handles }], round, &mut 0);
    }
}
