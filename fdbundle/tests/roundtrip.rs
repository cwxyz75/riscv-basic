//! The bundle's records written and read back (DSC2): every kind, a description at many numbers, a bundle over many messages,
//! the refusals of a reader that trusts nothing, and the count of handles (every one handed over or closed).

use fdbundle::*;
use std::collections::BTreeSet;

/// A consumer that keeps what it accepted, and a `close` that counts.
#[derive(Default)]
struct Sink {
    accepted: Vec<(u32, Vec<u32>, String, Vec<u64>)>,
    closed: Vec<u64>,
    refuse_kind: Option<&'static str>,
}

fn name(b: &Body<'_>) -> String {
    match b {
        Body::File { off, path } => format!(
            "file {off} {}",
            path.map_or(String::from("-"), |p| String::from_utf8_lossy(p)
                .into_owned())
        ),
        Body::Pipe { way } => format!("pipe {way:?}"),
        Body::Event => "event".into(),
        Body::Timer { clock } => format!("timer {clock}"),
        Body::Signal { mask } => format!("signal {mask:x}"),
        Body::Pid { pid, koid } => format!("pid {pid} {koid}"),
        Body::Memfd => "memfd".into(),
        Body::Socket(k) => format!("socket {k:?}"),
        Body::Unix {
            ty,
            role,
            local,
            peer,
            opts,
        } => format!(
            "unix {ty} {role} {opts:?} {} {}",
            String::from_utf8_lossy(local),
            peer.map_or(String::from("-"), |p| String::from_utf8_lossy(p)
                .into_owned())
        ),
        Body::Epoll => "epoll".into(),
        Body::EpollRegs { set, regs } => format!("regs {set} {}", regs.len()),
        Body::Alias { of } => format!("alias {of}"),
        Body::Cwd { path } => format!("cwd {}", String::from_utf8_lossy(path)),
        Body::Kept { .. } | Body::LockOwner { .. } | Body::LockToken | Body::Listening { .. } => {
            format!("{b:?}")
        }
        Body::Alarm { value, period } => format!("alarm {value} {period}"),
    }
}

impl Sink {
    fn read(&mut self, d: &mut Decoder, m: &Message) {
        // (two closures over one sink: the decoder calls them one at a time)
        let cell = std::cell::RefCell::new(std::mem::take(self));
        d.message(
            &m.bytes,
            &m.handles,
            &mut |e: Entry<'_>| {
                let mut s = cell.borrow_mut();
                let n = name(&e.body);
                if s.refuse_kind.is_some_and(|k| n.starts_with(k)) {
                    return Err(());
                }
                s.accepted
                    .push((e.flags, e.numbers.iter().collect(), n, e.handles.to_vec()));
                Ok(())
            },
            &mut |h| cell.borrow_mut().closed.push(h),
        );
        *self = cell.into_inner();
    }
}

fn all(msgs: &[Message]) -> BTreeSet<u64> {
    msgs.iter()
        .flat_map(|m| m.handles.iter().copied())
        .collect()
}

#[test]
fn every_kind_round_trips() {
    let mut w = Writer::new();
    w.description(
        flags::FILE_READ | flags::FILE_WRITE,
        &[3, 9],
        &Body::File {
            off: 77,
            path: Some(b"/tmp/a"),
        },
        &[100, 101],
    )
    .unwrap();
    w.description(
        flags::FILE_READ,
        &[4],
        &Body::File { off: 0, path: None },
        &[102],
    )
    .unwrap();

    w.description(
        flags::PIPE_TTY | flags::NONBLOCK,
        &[0, 1, 2],
        &Body::Pipe { way: Way::Duplex },
        &[103],
    )
    .unwrap();
    w.description(flags::EVENT_SEMAPHORE, &[5], &Body::Event, &[104, 105])
        .unwrap();
    w.description(0, &[6], &Body::Timer { clock: 1 }, &[106])
        .unwrap();
    w.description(0, &[7], &Body::Signal { mask: 0x8001 }, &[])
        .unwrap();
    w.description(0, &[8], &Body::Epoll, &[]).unwrap();
    w.description(
        flags::NONBLOCK,
        &[10],
        &Body::Pid {
            pid: 42,
            koid: 4242,
        },
        &[108],
    )
    .unwrap();
    w.description(
        flags::PID_ENDED,
        &[11],
        &Body::Pid {
            pid: 43,
            koid: 4343,
        },
        &[],
    )
    .unwrap();
    w.description(0, &[12, 13], &Body::Memfd, &[109, 110])
        .unwrap();
    w.cwd(b"/home/x", 107).unwrap();
    w.epoll_regs(
        8,
        &[
            Reg {
                fd: 3,
                events: 1,
                data: 0xdead_beef_0000_0001,
            },
            Reg {
                fd: 5,
                events: 4,
                data: 9,
            },
        ],
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    assert_eq!(msgs.len(), 1);
    let mut d = Decoder::new();
    let mut s = Sink::default();
    s.read(&mut d, &msgs[0]);
    assert!(s.closed.is_empty());
    let got: Vec<_> = s
        .accepted
        .iter()
        .map(|a| (a.1.clone(), a.2.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (vec![3, 9], "file 77 /tmp/a".to_string()),
            (vec![4], "file 0 -".to_string()),
            (vec![0, 1, 2], "pipe Duplex".to_string()),
            (vec![5], "event".to_string()),
            (vec![6], "timer 1".to_string()),
            (vec![7], format!("signal {:x}", 0x8001)),
            (vec![8], "epoll".to_string()),
            (vec![10], "pid 42 4242".to_string()),
            (vec![11], "pid 43 4343".to_string()),
            (vec![12, 13], "memfd".to_string()),
            (vec![], "cwd /home/x".to_string()),
            (vec![], "regs 8 2".to_string()),
        ]
    );
    assert_eq!(s.accepted[0].3, vec![100, 101]);
    assert_eq!(s.accepted[3].3, vec![104, 105]);
    assert_eq!(s.accepted[7].3, vec![108]);
    assert!(s.accepted[8].3.is_empty());
    assert_eq!(s.accepted[9].3, vec![109, 110]);
    assert_eq!(s.accepted[2].0, flags::PIPE_TTY | flags::NONBLOCK);
}

#[test]
fn registrations_read_back_as_written() {
    let regs: Vec<Reg> = (0..5000)
        .map(|i| Reg {
            fd: i,
            events: i * 3,
            data: u64::from(i) << 33,
        })
        .collect();
    let mut w = Writer::new();
    w.description(0, &[1], &Body::Epoll, &[]).unwrap();
    w.epoll_regs(1, &regs).unwrap();
    let msgs = w.finish().unwrap();
    let mut d = Decoder::new();
    let mut back: Vec<Reg> = Vec::new();
    for m in &msgs {
        d.message(
            &m.bytes,
            &m.handles,
            &mut |e| {
                if let Body::EpollRegs { set, regs } = e.body {
                    assert_eq!(set, 1);
                    back.extend(regs.iter());
                }
                Ok(())
            },
            &mut |_| panic!("nothing to close"),
        );
    }
    assert_eq!(back, regs);
}

#[test]
fn the_alarm_left_reads_back_and_a_short_one_is_refused() {
    let mut w = Writer::new();
    w.alarm(5_000_000_000, 1_000_000).unwrap();
    let msgs = w.finish().unwrap();
    let mut got = Vec::new();
    for m in &msgs {
        Decoder::new().message(
            &m.bytes,
            &m.handles,
            &mut |e| {
                if let Body::Alarm { value, period } = e.body {
                    got.push((value, period));
                }
                Ok(())
            },
            &mut |_| panic!("nothing to close"),
        );
    }
    assert_eq!(got, [(5_000_000_000, 1_000_000)]);
    // (a time left of 0 is no alarm: refused, not handed on)
    let mut w = Writer::new();
    w.alarm(0, 1_000_000).unwrap();
    for m in &w.finish().unwrap() {
        Decoder::new().message(
            &m.bytes,
            &m.handles,
            &mut |_| panic!("a record with no time left"),
            &mut |_| {},
        );
    }
}

#[test]
fn a_description_at_many_numbers_has_alias_records() {
    let numbers: Vec<u32> = (10..10 + 10_000).collect();
    let mut w = Writer::new();
    w.description(0, &numbers, &Body::Pipe { way: Way::Read }, &[1])
        .unwrap();
    let msgs = w.finish().unwrap();
    let mut d = Decoder::new();
    let mut s = Sink::default();
    for m in &msgs {
        s.read(&mut d, m);
    }
    let mut got: Vec<u32> = Vec::new();
    for a in &s.accepted {
        got.extend(&a.1);
    }
    assert_eq!(got, numbers);
    // the first record owns the handle, the aliases none
    assert_eq!(s.accepted[0].3, vec![1]);
    assert!(s.accepted[1..]
        .iter()
        .all(|a| a.3.is_empty() && a.2 == "alias 10"));
    assert!(s.closed.is_empty());
}

#[test]
fn five_thousand_descriptions_take_as_many_messages_as_they_need() {
    let mut w = Writer::new();
    for i in 0..5000u32 {
        w.description(
            0,
            &[3 + i],
            &Body::File {
                off: u64::from(i),
                path: Some(b"/some/path/to/a/file"),
            },
            &[1000 + u64::from(i), 9000 + u64::from(i)],
        )
        .unwrap();
    }
    let msgs = w.finish().unwrap();
    assert!(msgs.len() > 1);
    for m in &msgs {
        assert!(m.bytes.len() <= MAX_MESSAGE_BYTES);
        assert!(m.handles.len() <= MAX_MESSAGE_HANDLES);
    }
    let mut d = Decoder::new();
    let mut s = Sink::default();
    for m in &msgs {
        s.read(&mut d, m);
    }
    assert_eq!(s.accepted.len(), 5000);
    assert!(s.closed.is_empty());
    let want = all(&msgs);
    let used: BTreeSet<u64> = s
        .accepted
        .iter()
        .flat_map(|a| a.3.iter().copied())
        .collect();
    assert_eq!(want, used);
}

#[test]
fn a_record_too_big_for_a_message_is_refused_by_the_writer() {
    let mut w = Writer::new();
    let path = vec![b'a'; MAX_PATH + 1];
    assert_eq!(
        w.description(
            0,
            &[3],
            &Body::File {
                off: 0,
                path: Some(&path)
            },
            &[1]
        ),
        Err(Error::TooBig)
    );
    assert_eq!(w.cwd(&path, 1), Err(Error::TooBig));
    assert_eq!(
        w.description(0, &[], &Body::Event, &[1, 2]),
        Err(Error::Invalid)
    );
    assert_eq!(
        w.description(0, &[MAX_NUMBER], &Body::Event, &[1, 2]),
        Err(Error::Invalid)
    );
}

fn one_message(build: impl FnOnce(&mut Writer)) -> Message {
    let mut w = Writer::new();
    build(&mut w);
    let mut m = w.finish().unwrap();
    assert_eq!(m.len(), 1);
    m.remove(0)
}

#[test]
fn a_refused_record_does_not_refuse_the_ones_after_it() {
    // the consumer refuses the second; its handle is closed, the third is taken
    let m = one_message(|w| {
        w.description(0, &[3], &Body::Timer { clock: 0 }, &[11])
            .unwrap();
        w.description(0, &[4], &Body::Event, &[12, 13]).unwrap();
        w.description(0, &[5], &Body::Timer { clock: 0 }, &[14])
            .unwrap();
    });
    let mut d = Decoder::new();
    let mut s = Sink {
        refuse_kind: Some("event"),
        ..Sink::default()
    };
    s.read(&mut d, &m);
    assert_eq!(s.accepted.len(), 2);
    assert_eq!(s.closed, vec![12, 13]);
    // a refused number is not "given": a later record may use it
    assert!(!d.has(4));
    assert!(d.has(3) && d.has(5));
}

#[test]
fn numbers_given_twice_refuse_the_record() {
    let m = one_message(|w| {
        w.description(0, &[3, 4], &Body::Timer { clock: 0 }, &[11])
            .unwrap();
        // 4 again, in another record
        w.description(0, &[4, 6], &Body::Timer { clock: 0 }, &[12])
            .unwrap();
        // 7 twice in one record
        w.description(0, &[7, 7], &Body::Timer { clock: 0 }, &[13])
            .unwrap();
        w.description(0, &[8], &Body::Timer { clock: 0 }, &[14])
            .unwrap();
    });
    let mut d = Decoder::new();
    let mut s = Sink::default();
    s.read(&mut d, &m);
    assert_eq!(s.accepted.len(), 2);
    assert_eq!(s.closed, vec![12, 13]);
    assert!(!d.has(6) && !d.has(7));
}

#[test]
fn an_alias_or_registrations_of_a_number_that_did_not_come_are_refused() {
    let m = one_message(|w| {
        w.description(0, &[3], &Body::Epoll, &[]).unwrap();
        w.description(0, &[3], &Body::Epoll, &[]).unwrap(); // (3 twice)
        w.epoll_regs(
            9,
            &[Reg {
                fd: 1,
                events: 1,
                data: 1,
            }],
        )
        .unwrap();
        w.epoll_regs(
            3,
            &[Reg {
                fd: 1,
                events: 1,
                data: 1,
            }],
        )
        .unwrap();
    });
    let mut d = Decoder::new();
    let mut s = Sink::default();
    s.read(&mut d, &m);
    let names: Vec<_> = s.accepted.iter().map(|a| a.2.clone()).collect();
    assert_eq!(names, vec!["epoll".to_string(), "regs 3 1".to_string()]);
}

/// Hand-made messages: a header and records written by the test, not the writer.
/// (kind, handles, len, flags, numbers, bytes)
type Raw = (u16, u16, u32, u32, u32, Vec<u8>);

fn raw(count: u32, records: &[Raw]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&VERSION.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&count.to_le_bytes());
    for (kind, nh, len, flags, nnum, body) in records {
        b.extend_from_slice(&kind.to_le_bytes());
        b.extend_from_slice(&nh.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&nnum.to_le_bytes());
        b.extend_from_slice(body);
    }
    b
}

fn run(bytes: &[u8], handles: &[u64]) -> (Sink, Decoder) {
    let mut d = Decoder::new();
    let mut s = Sink::default();
    let m = Message {
        bytes: bytes.to_vec(),
        handles: handles.to_vec(),
    };
    s.read(&mut d, &m);
    (s, d)
}

#[test]
fn unknown_kinds_flags_and_handle_counts_close_their_handles() {
    // an unknown kind with two handles, then a good timer
    let timer_body = |n: u32| {
        let mut b = n.to_le_bytes().to_vec();
        b.extend_from_slice(&0i32.to_le_bytes());
        b
    };
    let bytes = raw(
        2,
        &[(99, 2, 0, 0, 0, vec![]), (4, 1, 8, 0, 1, timer_body(5))],
    );
    let (s, _) = run(&bytes, &[1, 2, 3]);
    assert_eq!(s.accepted.len(), 1);
    assert_eq!(s.accepted[0].3, vec![3]);
    assert_eq!(s.closed, vec![1, 2]);
    // an unknown flag bit
    let bytes = raw(1, &[(4, 1, 8, 1 << 20, 1, timer_body(5))]);
    let (s, _) = run(&bytes, &[1]);
    assert!(s.accepted.is_empty());
    assert_eq!(s.closed, vec![1]);
    // a timer with two handles
    let bytes = raw(1, &[(4, 2, 8, 0, 1, timer_body(5))]);
    let (s, _) = run(&bytes, &[1, 2]);
    assert!(s.accepted.is_empty());
    assert_eq!(s.closed, vec![1, 2]);
    // more handles named than came: refused, and the ones that came are closed at the end
    let bytes = raw(1, &[(4, 2, 8, 0, 1, timer_body(5))]);
    let (s, _) = run(&bytes, &[1]);
    assert!(s.accepted.is_empty());
    assert_eq!(s.closed, vec![1]);
    // a number past the limit, none where one is needed, a body of the wrong size
    let bytes = raw(1, &[(4, 1, 8, 0, 1, timer_body(MAX_NUMBER))]);
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bytes = raw(1, &[(4, 1, 4, 0, 0, 0i32.to_le_bytes().to_vec())]);
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bytes = raw(1, &[(4, 1, 5, 0, 1, vec![5, 0, 0, 0, 0])]);
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
}

#[test]
fn a_bad_header_closes_every_handle() {
    let (s, _) = run(&[], &[1, 2]);
    assert_eq!(s.closed, vec![1, 2]);
    let mut b = raw(0, &[]);
    b[0] = 9; // another version
    let (s, _) = run(&b, &[1, 2]);
    assert_eq!(s.closed, vec![1, 2]);
    // a record that is longer than the message: the rest is noise, its handles are closed
    let bytes = raw(1, &[(4, 1, 8000, 0, 1, vec![])]);
    let (s, _) = run(&bytes, &[7]);
    assert!(s.accepted.is_empty());
    assert_eq!(s.closed, vec![7]);
}

#[test]
fn handles_the_records_did_not_name_are_closed() {
    let m = one_message(|w| {
        w.description(0, &[3], &Body::Timer { clock: 0 }, &[11])
            .unwrap();
    });
    let mut hs = m.handles.clone();
    hs.extend([21, 22]);
    let (s, _) = run(&m.bytes, &hs);
    assert_eq!(s.accepted.len(), 1);
    assert_eq!(s.closed, vec![21, 22]);
}

/// DSC5: a pidfd has its handle exactly when it was not known to be over, and a memfd has its VMO and its stream.
#[test]
fn a_pidfd_and_a_memfd_check_their_handles_and_flags() {
    // (number 5, then the body)
    let pid_body = |pid: u32, koid: u64| {
        let mut b = 5u32.to_le_bytes().to_vec();
        b.extend_from_slice(&pid.to_le_bytes());
        b.extend_from_slice(&koid.to_le_bytes());
        b
    };
    // (kind 10: pid, 11: memfd)
    let ok = raw(1, &[(10, 1, 16, 0, 1, pid_body(1, 2))]);
    let (s, _) = run(&ok, &[1]);
    assert_eq!(s.accepted.len(), 1);
    // an ended one with a handle, a live one with none, an unknown flag, a body of the wrong size
    let bad = raw(1, &[(10, 1, 16, flags::PID_ENDED, 1, pid_body(1, 2))]);
    let (s, _) = run(&bad, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bad = raw(1, &[(10, 0, 16, 0, 1, pid_body(1, 2))]);
    let (s, _) = run(&bad, &[]);
    assert_eq!(s.accepted.len(), 0);
    let bad = raw(1, &[(10, 1, 16, 1 << 9, 1, pid_body(1, 2))]);
    let (s, _) = run(&bad, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bad = raw(1, &[(10, 1, 8, 0, 1, vec![5, 0, 0, 0, 0, 0, 0, 0])]);
    let (s, _) = run(&bad, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    // a memfd with one handle, or with a body
    let bad = raw(1, &[(11, 1, 4, 0, 1, vec![5, 0, 0, 0])]);
    let (s, _) = run(&bad, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bad = raw(1, &[(11, 2, 5, 0, 1, vec![5, 0, 0, 0, 9])]);
    let (s, _) = run(&bad, &[1, 2]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1, 2]));
    let good = raw(1, &[(11, 2, 4, 0, 1, vec![5, 0, 0, 0])]);
    let (s, _) = run(&good, &[1, 2]);
    assert_eq!(s.accepted.len(), 1);
}

/// A directory's description keeps its flag (bit 5; bit 4 is a pipe's shut write half and is unused for files).
#[test]
fn a_directory_keeps_its_flag() {
    let m = one_message(|w| {
        w.description(
            flags::FILE_READ | flags::FILE_DIRECTORY,
            &[11],
            &Body::File {
                off: 0,
                path: Some(b"/d"),
            },
            &[110],
        )
        .unwrap();
    });
    let mut d = Decoder::new();
    let mut s = Sink::default();
    s.read(&mut d, &m);
    assert_eq!(s.accepted[0].0, flags::FILE_READ | flags::FILE_DIRECTORY);
    assert_eq!(s.accepted[0].2, "file 0 /d");
}

/// An alias of a number no earlier record gave is refused, well formed as it is (the number's 4 bytes, then the 8 of `of`).
#[test]
fn an_alias_of_an_unknown_number_is_refused_though_well_formed() {
    let mut body = 12u32.to_le_bytes().to_vec();
    body.extend_from_slice(&777u64.to_le_bytes());
    let bytes = raw(1, &[(8, 0, 12, 0, 1, body)]);
    let (s, _) = run(&bytes, &[]);
    assert!(s.accepted.is_empty());
}

/// DSC3: a record with the shared flags' event carries it as its last handle, which the reader hands over apart from the kind's own; a kind that cannot
/// have one is refused whole (its handles closed), as is a record that says it has one and has no handle.
#[test]
fn the_shared_flags_event_is_the_last_handle() {
    let mut w = Writer::new();
    w.description(
        flags::SHARED | flags::PIPE_PAIR | flags::NONBLOCK,
        &[3],
        &Body::Pipe { way: Way::Duplex },
        &[200, 201],
    )
    .unwrap();
    w.description(flags::SHARED, &[4], &Body::Event, &[202, 203, 204])
        .unwrap();
    // (a file has no such flags; a pipe that names the flag with no handle at all)
    w.description(
        flags::SHARED,
        &[5],
        &Body::File { off: 0, path: None },
        &[205, 206],
    )
    .unwrap();
    w.description(flags::SHARED, &[6], &Body::Pipe { way: Way::Read }, &[])
        .unwrap();
    // (SC3: bits 3 and 4 of a stream's record were its shut halves; they are the kernel socket's now, and a record that has one is refused)
    w.description(
        flags::SHARED | flags::PIPE_PAIR | (1 << 3),
        &[7],
        &Body::Pipe { way: Way::Duplex },
        &[207, 208],
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    let mut d = Decoder::new();
    type Got = (u32, Vec<u32>, Vec<u64>, Option<u64>);
    let mut got: Vec<Got> = Vec::new();
    let mut closed = Vec::new();
    for m in &msgs {
        d.message(
            &m.bytes,
            &m.handles,
            &mut |e: Entry<'_>| {
                got.push((
                    e.flags,
                    e.numbers.iter().collect(),
                    e.handles.to_vec(),
                    e.event,
                ));
                Ok(())
            },
            &mut |h| closed.push(h),
        );
    }
    assert_eq!(
        got,
        vec![
            (
                flags::PIPE_PAIR | flags::NONBLOCK,
                vec![3],
                vec![200],
                Some(201)
            ),
            (0, vec![4], vec![202, 203], Some(204)),
        ]
    );
    closed.sort();
    assert_eq!(
        closed,
        vec![205, 206, 207, 208],
        "the file's two handles, and a stream's with a retired flag, are closed"
    );
}

fn sock(kind: SockKind) -> SocketBody {
    SocketBody {
        kind,
        rcv_ms: 1500,
        snd_ms: 250,
        linger: 2,
        linger_secs: 7,
        snd_buf: 8192,
        rcv_buf: 16384,
        nodelay: true,
        bound: Some(([10, 0, 2, 15], 8080)),
    }
}

/// SKT3: a network socket's record holds the handles its kind needs (none, one or two), then the description event when its flags are shared.
#[test]
fn a_socket_round_trips_with_the_handles_its_kind_needs() {
    let kinds = [
        (SockKind::Stream, 0),
        (SockKind::Datagram, 0),
        (SockKind::Listener, 1),
        (SockKind::Udp, 1),
        (SockKind::Connection, 2),
    ];
    for shared in [false, true] {
        let mut w = Writer::new();
        let mut next = 300u64;
        let mut want = Vec::new();
        for (i, (kind, n)) in kinds.iter().enumerate() {
            let hs: Vec<u64> = (0..*n + usize::from(shared))
                .map(|k| next + k as u64)
                .collect();
            next += 10;
            let fl = flags::NONBLOCK | flags::SOCK_SHUT_WR | if shared { flags::SHARED } else { 0 };
            w.description(fl, &[10 + i as u32], &Body::Socket(sock(*kind)), &hs)
                .unwrap();
            want.push((*kind, hs));
        }
        let msgs = w.finish().unwrap();
        let mut d = Decoder::new();
        let mut got = Vec::new();
        let mut closed = Vec::new();
        for m in &msgs {
            d.message(
                &m.bytes,
                &m.handles,
                &mut |e: Entry<'_>| {
                    let Body::Socket(k) = e.body else {
                        panic!("not a socket")
                    };
                    assert_eq!(k, sock(k.kind));
                    assert_eq!(e.flags, flags::NONBLOCK | flags::SOCK_SHUT_WR);
                    let mut hs = e.handles.to_vec();
                    hs.extend(e.event);
                    assert_eq!(e.event.is_some(), shared);
                    got.push((k.kind, hs));
                    Ok(())
                },
                &mut |h| closed.push(h),
            );
        }
        assert_eq!(got, want);
        assert!(closed.is_empty());
    }
}

/// A socket record that names the wrong number of handles for its kind, a kind that does not exist or a flag it does not have is refused, and its handles are closed.
#[test]
fn a_socket_with_the_wrong_handles_or_body_is_refused() {
    let mut body = Vec::new();
    {
        let mut w = Writer::new();
        w.description(0, &[3], &Body::Socket(sock(SockKind::Udp)), &[1])
            .unwrap();
        let m = w.finish().unwrap().remove(0);
        // (the record's body: after the message header, the record header and the one number)
        body.extend_from_slice(&m.bytes[8 + 16 + 4..]);
    }
    assert_eq!(body.len(), 38);
    // two handles for a datagram endpoint
    let bytes = raw(
        1,
        &[(
            13,
            2,
            4 + 38,
            0,
            1,
            [vec![3, 0, 0, 0], body.clone()].concat(),
        )],
    );
    let (s, _) = run(&bytes, &[1, 2]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1, 2]));
    // the right one
    let bytes = raw(
        1,
        &[(
            13,
            1,
            4 + 38,
            0,
            1,
            [vec![3, 0, 0, 0], body.clone()].concat(),
        )],
    );
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (1, vec![]));
    // a kind that does not exist, a linger that does not exist
    for (at, v) in [(0usize, 9u8), (1, 3), (2, 2), (3, 2)] {
        let mut b = body.clone();
        b[at] = v;
        let bytes = raw(1, &[(12, 1, 4 + 38, 0, 1, [vec![3, 0, 0, 0], b].concat())]);
        let (s, _) = run(&bytes, &[1]);
        assert_eq!(
            (s.accepted.len(), s.closed.clone()),
            (0, vec![1]),
            "byte {at}"
        );
    }
    // a body of the wrong size; a flag a socket does not have
    let bytes = raw(
        1,
        &[(
            13,
            1,
            4 + 37,
            0,
            1,
            [vec![3, 0, 0, 0], body[..37].to_vec()].concat(),
        )],
    );
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
    let bytes = raw(
        1,
        &[(
            13,
            1,
            4 + 38,
            flags::FILE_READ,
            1,
            [vec![3, 0, 0, 0], body].concat(),
        )],
    );
    let (s, _) = run(&bytes, &[1]);
    assert_eq!((s.accepted.len(), s.closed.clone()), (0, vec![1]));
}
#[test]
fn a_role_with_the_record_bit_has_one_handle_more() {
    use fdbundle::{unix_role_handles, UNIX_RECORD};
    for (role, n) in [
        (0u8, 0usize),
        (1, 1),
        (2, 1),
        (3, 1),
        (4, 1),
        (5, 2),
        (6, 1),
        (7, 1),
        (8, 0),
    ] {
        assert_eq!(unix_role_handles(role), Some(n));
        assert_eq!(unix_role_handles(role | UNIX_RECORD), Some(n + 1));
    }
    assert_eq!(unix_role_handles(9), None);
    assert_eq!(unix_role_handles(9 | UNIX_RECORD), None);
    // a record's role with its `R` is accepted by the decoder with the count the role says
    let mut w = Writer::new();
    w.description(
        0,
        &[4],
        &Body::Unix {
            ty: 1,
            role: 3 | UNIX_RECORD,
            local: b"",
            peer: None,
            opts: Default::default(),
        },
        &[10, 11],
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    let mut d = Decoder::new();
    let mut s = Sink::default();
    for m in &msgs {
        s.read(&mut d, m);
    }
    assert!(s.closed.is_empty());
    assert_eq!(s.accepted.len(), 1);
}

#[test]
fn an_af_unix_socket_round_trips_with_the_handles_its_role_has() {
    let mut w = Writer::new();
    // role 3, a connected stream: its socket (one handle: its rights ride in it), and the flags' event after it
    w.description(
        flags::SHARED | flags::NONBLOCK | flags::UNIX_SHUT_WR,
        &[4, 5],
        &Body::Unix {
            ty: 1,
            role: 3,
            local: b"\x01\x00/run/a",
            peer: Some(b"\x01\x00/run/b"),
            opts: fdbundle::UnixOpts {
                rcv_ms: 1500,
                snd_ms: 250,
                rcvbuf: 65536,
                sndbuf: 4096,
                reuse: true,
                peer_pid: 7,
            },
        },
        &[10, 12],
    )
    .unwrap();
    // role 1, bound, not shared
    w.description(
        0,
        &[6],
        &Body::Unix {
            ty: 2,
            role: 1,
            local: b"\x01\x00/x",
            peer: None,
            opts: Default::default(),
        },
        &[13],
    )
    .unwrap();
    // role 0, made only
    w.description(
        0,
        &[7],
        &Body::Unix {
            ty: 5,
            role: 0,
            local: b"",
            peer: None,
            opts: Default::default(),
        },
        &[],
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    let mut d = Decoder::new();
    let mut s = Sink::default();
    for m in &msgs {
        s.read(&mut d, m);
    }
    assert!(s.closed.is_empty());
    assert_eq!(s.accepted.len(), 3);
    assert_eq!(
        s.accepted[0].2,
        "unix 1 3 UnixOpts { rcv_ms: 1500, snd_ms: 250, rcvbuf: 65536, sndbuf: 4096, reuse: true, peer_pid: 7 } \u{1}\0/run/a \u{1}\0/run/b"
    );
    // (the event is the entry's own field, not one of its handles)
    assert_eq!(s.accepted[0].3, vec![10]);
    assert_eq!(s.accepted[1].3, vec![13]);
}

#[test]
fn an_af_unix_record_with_the_wrong_number_of_handles_or_a_bad_role_is_refused_and_its_handles_closed(
) {
    for (role, handles, ty) in [
        (3u8, vec![1u64, 2], 1u8), // a stream needs one
        (0, vec![1], 1),           // a fresh socket none
        (9, vec![], 1),            // no such role
        (1, vec![1], 3),           // no such type
    ] {
        let mut w = Writer::new();
        w.description(
            0,
            &[3],
            &Body::Unix {
                ty,
                role,
                local: b"",
                peer: None,
                opts: Default::default(),
            },
            &handles,
        )
        .unwrap();
        let msgs = w.finish().unwrap();
        let mut d = Decoder::new();
        let mut s = Sink::default();
        s.read(&mut d, &msgs[0]);
        assert!(s.accepted.is_empty(), "role {role} ty {ty}");
        let mut closed = s.closed.clone();
        closed.sort_unstable();
        assert_eq!(closed, handles);
    }
}

#[test]
fn a_message_without_the_records_whose_handles_were_skipped() {
    use fdbundle::without_skipped;
    // records of pipes, with one handle each (or two), and some handles skipped (0)
    let pipe = |way: u8| -> Raw {
        (2, 1, 5, 0, 1, {
            let mut b = 3u32.to_le_bytes().to_vec();
            b.push(way);
            b
        })
    };
    let a = raw(2, &[pipe(0), pipe(1)]);
    // nothing skipped: the message is the same
    let st = without_skipped(&a, &[10, 11]).unwrap();
    assert_eq!(
        (
            st.message.bytes.clone(),
            st.message.handles.clone(),
            st.dropped,
            st.unused.clone()
        ),
        (a.clone(), vec![10, 11], false, vec![])
    );
    // the first skipped: its record is left out, the count is lowered, the other handle stays
    let st = without_skipped(&a, &[0, 11]).unwrap();
    assert!(st.dropped && st.unused.is_empty());
    assert_eq!(st.message.handles, vec![11]);
    assert_eq!(st.message.bytes, raw(1, &[pipe(1)]));
    // a record with two handles of which one is skipped: the other is handed back to be closed
    let two: Raw = (2, 2, 5, 0, 1, {
        let mut b = 3u32.to_le_bytes().to_vec();
        b.push(2);
        b
    });
    let b = raw(2, &[two, pipe(0)]);
    let st = without_skipped(&b, &[20, 0, 22]).unwrap();
    assert_eq!(
        (st.unused.clone(), st.message.handles.clone(), st.dropped),
        (vec![20], vec![22], true)
    );
    // a message that is not well formed, or names more handles than there are, is refused whole
    assert!(without_skipped(&b[..10], &[1, 2, 3]).is_none());
    assert!(without_skipped(&b, &[1]).is_none());
    assert!(without_skipped(&[0u8; 8], &[]).is_none());
}

#[test]
fn the_records_an_exec_keeps_go_round() {
    let kept = [
        (
            Body::Kept {
                blocked: 5,
                ignored: 1 << 63,
                umask: 0o27,
            },
            vec![],
        ),
        (
            Body::LockOwner {
                dev: 1,
                ino: u64::MAX,
                can: 3,
                release: true,
            },
            vec![20],
        ),
        (Body::LockToken, vec![21]),
        (Body::Listening { at: 5 }, vec![23]),
    ];
    let mut w = Writer::new();
    for (body, hs) in &kept {
        w.process(body, hs).unwrap();
    }
    let mut d = Decoder::new();
    let mut got = Vec::new();
    for m in w.finish().unwrap() {
        d.message(
            &m.bytes,
            &m.handles,
            &mut |e| {
                got.push((format!("{:?}", e.body), e.handles.to_vec()));
                Ok(())
            },
            &mut |h| panic!("handle {h} refused"),
        );
    }
    let want: Vec<_> = kept
        .iter()
        .map(|(b, h)| (format!("{b:?}"), h.clone()))
        .collect();
    assert_eq!(got, want);
}

/// OT1: what the one writer for programs outside the C library makes (`Writer::standard`) beside a file with a stream, as the C library's reader (the decoder) sees it: a pipe, the
/// terminal at two numbers (`2>&1`: one description), the file and the working directory. A record the reader refuses loses only its own handles.
#[test]
fn the_standard_streams_writer_and_the_reader_agree() {
    let mut w = Writer::new();
    let tty = End {
        handle: 12,
        way: Way::Duplex,
        tty: true,
    };
    let pipe = End {
        handle: 11,
        way: Way::Read,
        tty: false,
    };
    w.standard(&[Some(pipe), Some(tty), Some(tty)], Some((b"/tmp", 13)))
        .unwrap();
    w.description(
        flags::FILE_WRITE,
        &[3],
        &Body::File { off: 0, path: None },
        &[14, 15],
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    assert_eq!(all(&msgs), [11, 12, 13, 14, 15].into_iter().collect());
    for refuse in [None, Some("pipe"), Some("file"), Some("cwd")] {
        let mut s = Sink {
            refuse_kind: refuse,
            ..Sink::default()
        };
        let mut d = Decoder::new();
        for m in &msgs {
            s.read(&mut d, m);
        }
        let got: Vec<_> = s
            .accepted
            .iter()
            .map(|(f, n, k, h)| (*f, n.clone(), k.as_str(), h.clone()))
            .collect();
        let mut want = vec![
            (0, vec![0], "pipe Read", vec![11]),
            (flags::PIPE_TTY, vec![1, 2], "pipe Duplex", vec![12]),
            (0, vec![], "cwd /tmp", vec![13]),
            (flags::FILE_WRITE, vec![3], "file 0 -", vec![14, 15]),
        ];
        let mut closed = Vec::new();
        want.retain(|(_, _, k, h)| {
            let refused = refuse.is_some_and(|r| k.starts_with(r));
            if refused {
                closed.extend_from_slice(h);
            }
            !refused
        });
        assert_eq!(got, want, "refusing {refuse:?}");
        assert_eq!(s.closed, closed, "refusing {refuse:?}");
    }
}

/// OT1: no stream and no directory is a bundle of no messages; one stream alone is a record at its own number.
#[test]
fn the_standard_streams_writer_writes_only_what_it_is_given() {
    let mut w = Writer::new();
    w.standard(&[None, None, None], None).unwrap();
    assert!(w.finish().unwrap().is_empty());
    let mut w = Writer::new();
    let out = End {
        handle: 5,
        way: Way::Write,
        tty: false,
    };
    w.standard(&[None, Some(out), None], None).unwrap();
    let msgs = w.finish().unwrap();
    let mut s = Sink::default();
    s.read(&mut Decoder::new(), &msgs[0]);
    assert_eq!(s.accepted, [(0, vec![1], "pipe Write".into(), vec![5])]);
}

#[test]
fn a_starter_gives_open_files_as_file_records() {
    let file = FileEnd {
        conn: 10,
        stream: 11,
        read: false,
        write: true,
        append: true,
        off: 0,
        path: b"/tmp/a",
    };
    // `>> a >[2=1]`, and `< /dev/null`: a file with no stream has its connection alone
    let device = FileEnd {
        conn: 12,
        stream: 0,
        read: true,
        write: false,
        append: false,
        off: 5,
        path: b"/dev/null",
    };
    let mut w = Writer::new();
    w.given(
        &[
            Some(Given::File(device)),
            Some(Given::File(file)),
            Some(Given::File(file)),
        ],
        Some((b"/tmp", 13)),
    )
    .unwrap();
    let msgs = w.finish().unwrap();
    let mut s = Sink::default();
    let mut d = Decoder::new();
    for m in &msgs {
        s.read(&mut d, m);
    }
    let got = |n: usize| {
        (
            s.accepted[n].0,
            s.accepted[n].1.clone(),
            &s.accepted[n].2,
            s.accepted[n].3.clone(),
        )
    };
    assert_eq!(
        got(0),
        (
            flags::FILE_READ,
            vec![0],
            &"file 5 /dev/null".to_string(),
            vec![12]
        )
    );
    assert_eq!(
        got(1),
        (
            flags::FILE_WRITE | flags::FILE_APPEND,
            vec![1, 2],
            &"file 0 /tmp/a".to_string(),
            vec![10, 11]
        )
    );
    assert_eq!(got(2).2, "cwd /tmp");
    assert!(s.closed.is_empty());
}
