//! Tests added after the independent review of S4a: ambiguity, unreferenced authority, encoder
//! and decoder being duals, stricter framing, and round-trip properties for accepted input.

use proto::bootimg::{self, BootImageError};
use proto::file::{self, FrameError, Request};
use proto::launch::{self, Spawn};
use proto::startup::{Role, Startup, StartupError};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn startup_refuses_ambiguous_namespaces_and_nul() {
    let enc = |s: &Startup| s.encode().map(|e| e.inline().unwrap());
    let dup = Startup::with(&[], &[], &[(b"/", 0), (b"/", 1)], &[]).unwrap();
    assert_eq!(enc(&dup), Err(StartupError::BadNamespace));
    let odd = Startup::with(&[], &[], &[(b"../x", 0)], &[]).unwrap();
    assert_eq!(enc(&odd), Err(StartupError::BadNamespace));
    let empty = Startup::with(&[], &[], &[(b"", 0)], &[]).unwrap();
    assert_eq!(enc(&empty), Err(StartupError::BadNamespace));
    let nul = Startup::with(&[b"a\0b"], &[], &[], &[]).unwrap();
    assert_eq!(enc(&nul), Err(StartupError::NulInString));
    // the decoder refuses the same bytes even if a hostile encoder produced them
    let good = Startup::with(&[], &[], &[(b"/a", 0), (b"/", 1)], &[(Role::ServiceFs, 2)]).unwrap();
    let mut bytes = good.encode().unwrap().inline().unwrap();
    assert_eq!(Startup::decode(&bytes, 3).unwrap(), good);
    let at = bytes.iter().position(|&b| b == b'/').unwrap();
    bytes[at] = b'.';
    assert_eq!(Startup::decode(&bytes, 3), Err(StartupError::BadNamespace));
}

/// OT6 (S4-SPEC, amendment 2026-12-30 (sixth)): the numbers the stream roles `STDIN`, `STDOUT` and `Stderr` had (1, 2 and 17) are unknown: a message that names
/// one is refused whole.
#[test]
fn startup_refuses_the_withdrawn_stream_roles() {
    let s = Startup::with(&[], &[], &[], &[(Role::ServiceFs, 0)]).unwrap();
    let good = s.encode().unwrap().inline().unwrap();
    // (the message ends with its one role: the role's number, then the handle's index)
    let at = good.len() - 8;
    assert_eq!(good[at..at + 4], 3u32.to_le_bytes());
    for n in [1u32, 2, 17] {
        assert_eq!(Role::from_u32(n), None, "role number {n}");
        let mut bytes = good.to_vec();
        bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
        assert_eq!(
            Startup::decode(&bytes, 1),
            Err(StartupError::UnknownRole),
            "role number {n}"
        );
    }
}

#[test]
fn startup_refuses_handles_nobody_refers_to() {
    let s = Startup::with(&[], &[], &[], &[(Role::ServiceFs, 0)]).unwrap();
    let bytes = s.encode().unwrap().inline().unwrap();
    assert!(Startup::decode(&bytes, 1).is_ok());
    assert_eq!(
        Startup::decode(&bytes, 2),
        Err(StartupError::UnreferencedHandle)
    );
    assert_eq!(
        Startup::decode(&bytes, 9),
        Err(StartupError::UnreferencedHandle)
    );
}

#[test]
fn the_startup_encoder_is_the_decoders_dual() {
    let dup_role =
        Startup::with(&[], &[], &[], &[(Role::ServiceFs, 0), (Role::ServiceFs, 1)]).unwrap();
    assert_eq!(dup_role.encode(), Err(StartupError::DuplicateRole));
    let dup_idx = Startup::with(
        &[],
        &[],
        &[],
        &[(Role::ServiceFs, 0), (Role::ServiceLaunch, 0)],
    )
    .unwrap();
    assert_eq!(dup_idx.encode(), Err(StartupError::DuplicateHandle));
    let ns_vs_role = Startup::with(&[], &[], &[(b"/", 0)], &[(Role::ServiceFs, 0)]).unwrap();
    assert_eq!(ns_vs_role.encode(), Err(StartupError::DuplicateHandle));
}

#[test]
fn startup_golden_with_environment_pins_the_order() {
    // args ["a"], env ["E=1"], no namespace, roles [(ServiceLaunch, 0)], one handle
    let want: Vec<u8> = "52 41 54 53 02 00 00 00 01 00 00 00 01 00 00 00 00 00 00 00 01 00 00 00 \
         0c 00 00 00 ff ff ff ff \
         04 00 00 00 00 00 00 00 \
         01 00 00 00 61 \
         03 00 00 00 45 3d 31"
        .split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect();
    let s = Startup::with(&[b"a"], &[b"E=1"], &[], &[(Role::ServiceLaunch, 0)]).unwrap();
    assert_eq!(s.encode().unwrap().inline().unwrap(), want);
    let d = Startup::decode(&want, 1).unwrap();
    assert_eq!((d.args.len(), d.env.len()), (1, 1));
    assert_eq!(d.args[0], b"a");
    assert_eq!(d.env[0], b"E=1");
}

#[test]
fn boot_images_refuse_overlap_and_odd_names() {
    let files: [(&[u8], &[u8]); 2] = [(b"a", b"hi"), (b"bc", b"xyz")];
    let mut img = bootimg::build(&files).unwrap().to_vec();
    img[23..27].copy_from_slice(&0x1000u32.to_le_bytes()); // "bc" now shares "a"'s extent
    assert_eq!(bootimg::parse(&img), Err(BootImageError::Overlap));
    for bad in [
        &b"../x"[..],
        b"/abs",
        b"a/../b",
        b"a//b",
        b"n\0ul",
        b".",
        b"a/",
    ] {
        let one: [(&[u8], &[u8]); 1] = [(bad, b"1")];
        assert_eq!(
            bootimg::build(&one),
            Err(BootImageError::BadName),
            "{bad:?}"
        );
    }
    let ok: [(&[u8], &[u8]); 2] = [(b"fixtures/hello.txt", b"1"), (b"init", b"2")];
    assert!(bootimg::parse(&bootimg::build(&ok).unwrap()).is_ok());
}

#[test]
fn file_framing_is_strict() {
    assert_eq!(file::MAX_MESSAGE, 33 * 1024);
    let big = vec![0u8; file::MAX_IO + 1];
    let req = Request {
        txid: 1,
        op: file::op::WRITE,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: &big,
    };
    assert_eq!(req.encode(), Err(FrameError::TooBig));
    let max = vec![0u8; file::MAX_IO];
    let ok = Request {
        payload: &max,
        ..req.clone()
    };
    let bytes = ok.encode().unwrap();
    assert!(bytes.len() <= file::MAX_MESSAGE);
    assert!(file::decode_request(&bytes).is_ok());
    let bad_flags = Request {
        flags: 0x40, // (0x10 is NOFOLLOW since UV1, 0x20 APPEND since STR9)
        payload: b"",
        ..req.clone()
    }
    .encode()
    .unwrap();
    assert_eq!(file::decode_request(&bad_flags), Err(FrameError::BadBits));
    let bad_rights = Request {
        rights: 0x40, // (0x10 is PUBLISH since slice SD, 0x20 EXECUTE since DL4)
        payload: b"",
        ..req.clone()
    }
    .encode()
    .unwrap();
    assert_eq!(file::decode_request(&bad_rights), Err(FrameError::BadBits));
}

#[test]
fn accepted_input_round_trips() {
    let mut rng = Rng(99);
    let seed_req = Request {
        txid: 3,
        op: file::op::OPEN,
        flags: 1,
        rights: 3,
        a: 5,
        b: 6,
        payload: b"dir/file",
    }
    .encode()
    .unwrap();
    let seed_spawn = Spawn {
        bound: false,
        in_job: false,
        txid: 2,
        image_offset: 16,
        image_len: 256,
        processes: 0,
        startup: b"abcd",
    }
    .encode()
    .unwrap();
    let seed_img = bootimg::build(&[(b"a", b"hi"), (b"bc/d", b"xyz")])
        .unwrap()
        .to_vec();
    for _ in 0..30_000 {
        let mutate = |seed: &[u8], rng: &mut Rng| {
            let mut b = seed.to_vec();
            for _ in 0..1 + rng.below(3) {
                let i = rng.below(b.len() as u64) as usize;
                b[i] = rng.next() as u8;
            }
            b
        };
        let b = mutate(&seed_req, &mut rng);
        if let Ok(r) = file::decode_request(&b) {
            assert_eq!(r.encode().unwrap(), b, "an accepted request is canonical");
        }
        let b = mutate(&seed_spawn, &mut rng);
        if let Ok(s) = launch::decode_spawn(&b) {
            // the pad word must be zero and the lengths exact, so the encoding is canonical
            assert_eq!(s.encode().unwrap(), b);
        }
        let b = mutate(&seed_img, &mut rng);
        if let Ok(entries) = bootimg::parse(&b) {
            for e in &entries {
                assert!(bootimg::find(&b, &entries, e.name).is_some());
            }
        }
    }
}

#[test]
fn boot_images_refuse_names_that_are_both_file_and_directory() {
    let clash: [(&[u8], &[u8]); 2] = [(b"bin", b"1"), (b"bin/ls", b"2")];
    assert_eq!(bootimg::build(&clash), Err(BootImageError::Conflict));
    let dup: [(&[u8], &[u8]); 2] = [(b"a", b"1"), (b"a", b"2")];
    assert_eq!(bootimg::build(&dup), Err(BootImageError::DuplicateName));
    // `bin` and `binary` are different names
    let fine: [(&[u8], &[u8]); 2] = [(b"bin/ls", b"1"), (b"binary", b"2")];
    assert!(bootimg::build(&fine).is_ok());
}

#[test]
fn startup_namespace_prefixes_are_checked_paths() {
    use proto::startup::valid_prefix;
    for ok in [&b"/"[..], b"/svc", b"/dev/net", b"/a.b/c-d"] {
        assert!(valid_prefix(ok), "{:?}", core::str::from_utf8(ok));
    }
    for bad in [
        &b""[..],
        b"svc",
        b"./x",
        b"/svc/",
        b"//x",
        b"/a//b",
        b"/a/../b",
        b"/a/./b",
        b"/a b",
        b"/nul\0",
        &[b'/'; 4097][..],
    ] {
        assert!(!valid_prefix(bad), "{:?}", bad);
    }
    // a message with a /svc entry round-trips, and 245 entries are more handles than a launch request carries
    let s = Startup::with(&[], &[], &[(b"/", 0), (b"/svc", 1), (b"/dev", 2)], &[]).unwrap();
    let bytes = s.encode().unwrap().inline().unwrap();
    assert_eq!(Startup::decode(&bytes, 3).unwrap(), s);
    let mut many = Startup::default();
    for i in 0..253 {
        many.push_namespace(format!("/n{i}").as_bytes(), i).unwrap();
    }
    assert_eq!(many.encode(), Err(StartupError::TooBig));
}

/// OT7: the startup message has no `.`: the working directory travels only as the descriptor bundle's record. The encoder refuses
/// one, and so does the decoder given a message some other writer made (here a `/` entry with its byte changed).
#[test]
fn a_dot_namespace_entry_is_refused() {
    assert!(!proto::startup::valid_prefix(b"."));
    let dot = Startup::with(&[], &[], &[(b".", 0)], &[]).unwrap();
    assert_eq!(dot.encode().map(|_| ()), Err(StartupError::BadNamespace));
    let root = Startup::with(&[], &[], &[(b"/", 0)], &[]).unwrap();
    let mut bytes = root.encode().unwrap().inline().unwrap();
    let slash: Vec<usize> = (0..bytes.len()).filter(|&i| bytes[i] == b'/').collect();
    assert_eq!(slash.len(), 1, "the entry's prefix is the one slash");
    assert!(Startup::decode(&bytes, 1).is_ok());
    bytes[slash[0]] = b'.';
    assert_eq!(Startup::decode(&bytes, 1), Err(StartupError::BadNamespace));
}
