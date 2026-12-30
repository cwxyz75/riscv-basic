//! Wire-format tests. The golden byte strings were worked out by hand from S4-SPEC.md, not
//! produced by running the encoder.

use proto::bootimg::{self, BootImageError};
use proto::console::{self, Control, ControlError};
use proto::file::{self, DirEntry, FrameError, PathError, Reply, Request};
use proto::launch::{self, LaunchError, Spawn};
use proto::startup::{Encoded, Role, Startup, StartupError};

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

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

// --- startup message ---

use falloc::FVec;

fn fv(v: &[u8]) -> FVec<u8> {
    FVec::try_from_slice(v).unwrap()
}
fn fvv(v: Vec<Vec<u8>>) -> FVec<FVec<u8>> {
    FVec::try_collect(v.iter().map(|x| fv(x))).unwrap()
}
fn fvn(v: Vec<(Vec<u8>, u32)>) -> FVec<(FVec<u8>, u32)> {
    FVec::try_collect(v.iter().map(|(p, i)| (fv(p), *i))).unwrap()
}
fn fvr(v: Vec<(Role, u32)>) -> FVec<(Role, u32)> {
    FVec::try_collect(v).unwrap()
}

fn sample_startup() -> Startup {
    Startup::with(
        &[b"ls", b"-l"],
        &[],
        &[(b".", 0)],
        &[(Role::Stdin, 1), (Role::Stdout, 2)],
    )
    .unwrap()
}

const STARTUP_HEX: &str =
    "52 41 54 53  02 00 00 00  02 00 00 00  00 00 00 00  01 00 00 00  02 00 00 00 \
     0c 00 00 00  ff ff ff ff \
     01 00 00 00 2e  00 00 00 00 \
     01 00 00 00 01 00 00 00  02 00 00 00 02 00 00 00 \
     02 00 00 00 6c 73  02 00 00 00 2d 6c";

/// The same message with the strings in a VMO, the fourth of four handles (index 3).
const STARTUP_SPLIT_HEAD_HEX: &str =
    "52 41 54 53  02 00 00 00  02 00 00 00  00 00 00 00  01 00 00 00  02 00 00 00 \
     0c 00 00 00  03 00 00 00 \
     01 00 00 00 2e  00 00 00 00 \
     01 00 00 00 01 00 00 00  02 00 00 00 02 00 00 00";
const STARTUP_SPLIT_STRINGS_HEX: &str = "02 00 00 00 6c 73  02 00 00 00 2d 6c";

fn sp(p: &[u8]) -> Result<Vec<&[u8]>, PathError> {
    file::split_path(p).map(|i| i.collect())
}

fn enc(s: &Startup) -> Vec<u8> {
    s.encode().unwrap().inline().unwrap().to_vec()
}

fn dec_hits(
    a: u64,
    b: &[u8],
) -> Result<(Vec<file::QueryHit<'_>>, Option<file::Resume<'_>>), FrameError> {
    file::decode_hits(a, b).map(|(h, r)| (h.collect(), r))
}

fn dec_list(b: &[u8]) -> Option<(u32, proto::devmgr::Status, Vec<proto::devmgr::PciEntry>)> {
    proto::devmgr::decode_list_pci_reply(b).map(|(t, s, e)| (t, s, e.collect()))
}

type Claim = Option<(u32, proto::devmgr::Status, Option<proto::devmgr::PciClaim>)>;

fn dec_claim(b: &[u8]) -> Claim {
    proto::devmgr::decode_claim_pci_reply(b).ok()
}

fn dec_claim_arg(a: &[u8]) -> Option<proto::devmgr::PciClaim> {
    proto::devmgr::decode_claim_arg(a).ok()
}

fn dec_names(b: &[u8]) -> Result<Vec<&[u8]>, FrameError> {
    file::decode_names(b).map(|n| n.collect())
}

fn dec_entries(b: &[u8]) -> Result<Vec<DirEntry<'_>>, FrameError> {
    file::decode_entries(b).map(|e| e.collect())
}

#[test]
fn startup_names_a_drivers_interrupts_by_what_they_are_for() {
    use proto::devmgr::IRQ_CONFIG;
    assert_eq!(Role::device_irq(IRQ_CONFIG), Some(Role::DeviceIrqConfig));
    for q in 0..proto::startup::MAX_DEVICE_IRQ_QUEUES {
        let r = Role::device_irq(q).unwrap();
        assert_eq!(r.device_irq_what(), Some(q));
        assert_eq!(Role::from_u32(r.to_u32()), Some(r));
    }
    assert_eq!(
        Role::device_irq(proto::startup::MAX_DEVICE_IRQ_QUEUES),
        None
    );
    assert_eq!(Role::DeviceIrqConfig.device_irq_what(), Some(IRQ_CONFIG));
    assert_eq!(Role::Debug.device_irq_what(), None);
    assert_eq!(
        (
            Role::DeviceIrqConfig.to_u32(),
            Role::DeviceIrqQueue(0).to_u32(),
            Role::DeviceIrqQueue(7).to_u32()
        ),
        (44, 0x1000, 0x1007)
    );
    // IOL4: MSI-X's 2047 queues have roles, and no more
    assert_eq!(
        Role::device_irq(2046),
        Some(Role::DeviceIrqQueue(2046)),
        "the last queue of a 2048-entry table"
    );
    assert_eq!(Role::device_irq(2047), None);
    assert_eq!(
        Role::device_irq_what(Role::DeviceIrqQueue(2046)),
        Some(2046)
    );
    assert_eq!(
        Role::from_u32(0x1000 + 2046),
        Some(Role::DeviceIrqQueue(2046))
    );
    assert_eq!(
        Role::from_u32(0x1000 + 2047),
        None,
        "at the end of the range"
    );
    assert_eq!(Role::from_u32(0xfff), None);
    assert_eq!(Role::from_u32(45), None, "the old queue roles are gone");
    // the wire numbers and the decoder agree for every role there is
    for v in 0..0x2000u32 {
        if let Some(r) = Role::from_u32(v) {
            assert_eq!(r.to_u32(), v, "{r:?}");
        }
    }
    // the last queue's role survives a startup message
    let s = Startup::with(
        &[b"drv"],
        &[],
        &[],
        &[(Role::DeviceIrqConfig, 0), (Role::DeviceIrqQueue(2046), 1)],
    )
    .unwrap();
    let b = enc(&s);
    assert_eq!(Startup::decode(&b, 2).unwrap(), s);
    // a driver's startup with its interrupts round-trips
    let s = Startup::with(
        &[b"blkd"],
        &[],
        &[],
        &[(Role::DeviceIrqConfig, 0), (Role::DeviceIrqQueue(0), 1)],
    )
    .unwrap();
    let b = s.encode().unwrap().inline().unwrap();
    let d = Startup::decode(&b, 2).unwrap();
    assert_eq!(d, s);
    assert_eq!(d.handle_of(Role::DeviceIrqQueue(0)), Some(1));
}

#[test]
fn startup_v2_golden_bytes() {
    let want = hex(STARTUP_HEX);
    assert_eq!(want.len(), 32 + 9 + 16 + 12);
    assert_eq!(enc(&sample_startup()), want);
    assert_eq!(Startup::decode(&want, 3).unwrap(), sample_startup());
}

#[test]
fn startup_v2_split_golden_bytes() {
    let s = sample_startup();
    let (head, strings) = (hex(STARTUP_SPLIT_HEAD_HEX), hex(STARTUP_SPLIT_STRINGS_HEX));
    // the strings handle is the fourth of four; the caller names where it goes
    assert_eq!(
        s.encode_with_handles(3).unwrap(),
        // inline while small: the split layout is only for a message that needs it
        Encoded::Inline(fv(&hex(STARTUP_HEX)))
    );
    let h = Startup::decode_head(&head, 4).unwrap();
    assert_eq!(
        (h.argc, h.envc, h.strings_len, h.strings_handle),
        (2, 0, 12, Some(3))
    );
    assert_eq!(h.with_strings(&strings).unwrap(), s);
    // a split message is not an inline one
    assert_eq!(Startup::decode(&head, 4), Err(StartupError::BlockMissing));
    // the head with its handle missing, a short or a long block
    assert_eq!(Startup::decode_head(&head, 3), Err(StartupError::BadIndex));
    assert_eq!(h.with_strings(&strings[1..]), Err(StartupError::Truncated));
    let mut long = strings.clone();
    long.push(0);
    assert_eq!(h.with_strings(&long), Err(StartupError::TrailingBytes));
    // and the encoder produces exactly this head for strings over the inline limit
    let big = Startup {
        args: fvv(vec![vec![b'a'; 40_000]]),
        namespace: fvn(vec![(b".".to_vec(), 0)]),
        roles: fvr(vec![(Role::Stdin, 1), (Role::Stdout, 2)]),
        ..Startup::default()
    };
    let Encoded::Split { head, strings } = big.encode().unwrap() else {
        panic!("inline")
    };
    assert_eq!(head.len(), 32 + 9 + 16);
    assert_eq!(&head[24..32], &[0x44, 0x9c, 0, 0, 3, 0, 0, 0]); // strings_len 40,004; handle index 3
    assert_eq!(strings.len(), 40_004);
}

#[test]
fn startup_rejects_every_kind_of_malformation() {
    let good = hex(STARTUP_HEX);
    let d = |b: &[u8], n| Startup::decode(b, n);
    // too few handles for the indices
    assert_eq!(d(&good, 2), Err(StartupError::BadIndex));
    // truncated anywhere
    for cut in 0..good.len() {
        assert!(d(&good[..cut], 3).is_err(), "cut at {cut}");
    }
    // trailing bytes
    let mut t = good.clone();
    t.push(0);
    assert_eq!(d(&t, 3), Err(StartupError::TrailingBytes));
    // magic and version
    let mut m = good.clone();
    m[0] ^= 1;
    assert_eq!(d(&m, 3), Err(StartupError::BadMagic));
    let mut v = good.clone();
    v[4] = 1;
    assert_eq!(d(&v, 3), Err(StartupError::BadVersion));
    // a count larger than the bytes available (no count limit: only the bytes bound it)
    for at in [8usize, 12] {
        let mut c = good.clone();
        c[at + 3] = 0x7f;
        assert!(d(&c, 3).is_err());
    }
    let mut c = good.clone();
    c[8] = 9;
    assert!(d(&c, 3).is_err());
    // unknown role (13: the retired BlkIrq) and duplicate role (both Stdin)
    let mut r = good.clone();
    let n = r.len() - 12;
    r[n - 8] = 13;
    assert_eq!(d(&r, 3), Err(StartupError::UnknownRole));
    let mut r = good.clone();
    r[n - 8] = 1;
    assert_eq!(d(&r, 3), Err(StartupError::DuplicateRole));
    // the same handle index twice (stdout also uses index 1)
    let mut x = good.clone();
    x[n - 4] = 1;
    assert_eq!(d(&x, 3), Err(StartupError::DuplicateHandle));
    // too many handles claimed, message too big
    assert_eq!(
        d(&good, proto::startup::MAX_HANDLES + 1),
        Err(StartupError::TooBig)
    );
    assert_eq!(
        d(&vec![0u8; proto::startup::MAX_BYTES + 1], 3),
        Err(StartupError::TooBig)
    );
    // strings_len larger than the block bound; a string of 131,072 bytes
    let mut b = good.clone();
    b[24..28].copy_from_slice(&(proto::startup::BLOCK_MAX as u32 + 1).to_le_bytes());
    assert_eq!(d(&b, 3), Err(StartupError::TooBig));
    let mut s = Startup::default();
    s.args
        .try_push(fv(&vec![b'x'; proto::startup::ARG_STRLEN_MAX]))
        .unwrap();
    assert_eq!(s.encode(), Err(StartupError::StringTooLong));
}

#[test]
fn startup_carries_100000_arguments() {
    let args: Vec<Vec<u8>> = (0..100_000u32)
        .map(|i| format!("arg{i}").into_bytes())
        .collect();
    let env: Vec<Vec<u8>> = (0..1000u32)
        .map(|i| format!("VAR{i}={}", "x".repeat(990)).into_bytes())
        .collect();
    let s = Startup {
        args: fvv(args),
        env: fvv(env),
        namespace: fvn(vec![(b".".to_vec(), 0)]),
        roles: fvr(vec![(Role::Stdin, 1), (Role::Stdout, 2)]),
    };
    let total: usize = s.args.iter().chain(&s.env).map(|x| x.len()).sum();
    assert!(total > 1_700_000, "{total}");
    let Encoded::Split { head, strings } = s.encode().unwrap() else {
        panic!("inline")
    };
    assert!(head.len() < 100);
    // the strings VMO is the fourth handle of four
    let h = Startup::decode_head(&head, 4).unwrap();
    assert_eq!((h.argc, h.envc, h.strings_handle), (100_000, 1000, Some(3)));
    assert_eq!(h.with_strings(&strings).unwrap(), s);
    // and the inline decoder will not take it
    assert_eq!(Startup::decode(&head, 4), Err(StartupError::BlockMissing));
    // strings over the block bound are refused by the encoder
    let huge = Startup {
        args: fvv(vec![vec![b'a'; 100_000]; 45]),
        ..Startup::default()
    };
    assert_eq!(huge.encode(), Err(StartupError::TooBig));
}

#[test]
fn startup_string_length_boundary_is_linuxs() {
    let at = |n: usize| Startup {
        args: fvv(vec![vec![b'q'; n]]),
        ..Startup::default()
    };
    // 131,071 bytes (and the NUL) pass; 131,072 is StringTooLong
    let Encoded::Split { head, strings } = at(131_071).encode().unwrap() else {
        panic!("inline")
    };
    // (no handles are named, so the VMO is handle 0)
    let h = Startup::decode_head(&head, 1).unwrap();
    assert_eq!(h.with_strings(&strings).unwrap(), at(131_071));
    assert_eq!(at(131_072).encode(), Err(StartupError::StringTooLong));
    // a decoder meets a hand-made 131,072-byte string and refuses it
    let mut block = (131_072u32).to_le_bytes().to_vec();
    block.extend(vec![b'q'; 131_072]);
    let mut head = hex("52 41 54 53 02 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00");
    head.extend_from_slice(&(block.len() as u32).to_le_bytes());
    head.extend_from_slice(&0u32.to_le_bytes());
    let h = Startup::decode_head(&head, 1).unwrap();
    assert_eq!(h.with_strings(&block), Err(StartupError::StringTooLong));
}

#[test]
fn startup_names_up_to_252_handles() {
    let mk = |ns: usize, roles: usize| Startup {
        namespace: fvn((0..ns)
            .map(|i| (format!("/n{i}").into_bytes(), i as u32))
            .collect()),
        roles: fvr((0..roles)
            .map(|i| (Role::from_u32(1 + i as u32).unwrap(), (ns + i) as u32))
            .collect()),
        ..Startup::default()
    };
    // 244 namespace entries and 8 roles: 252 handles
    let s = mk(244, 8);
    let b = enc(&s);
    assert_eq!(Startup::decode(&b, 252).unwrap(), s);
    // 253 is one more than a launch request carries beside the image
    let s = mk(245, 8);
    assert_eq!(s.encode(), Err(StartupError::TooBig));
    assert_eq!(Startup::decode(&b, 253), Err(StartupError::TooBig));
    assert_eq!(
        proto::startup::MAX_HANDLES,
        abi::limits::MAX_MSG_HANDLES - 1
    );
}

#[test]
fn a_split_header_whose_handle_a_role_also_names_is_a_duplicate() {
    // roles: Stdin -> index 1, Stdout -> index 2; the strings handle is index 1 too
    let mut head = hex(STARTUP_SPLIT_HEAD_HEX);
    head[28] = 1;
    assert_eq!(
        Startup::decode_head(&head, 4),
        Err(StartupError::DuplicateHandle)
    );
    // or a namespace entry's (index 0)
    let mut head = hex(STARTUP_SPLIT_HEAD_HEX);
    head[28] = 0;
    assert_eq!(
        Startup::decode_head(&head, 4),
        Err(StartupError::DuplicateHandle)
    );
    // the encoder will not name an index a role holds, either
    let mut s = sample_startup();
    s.args = fvv(vec![vec![b'a'; 40_000]]);
    assert_eq!(s.encode_with_handles(2), Err(StartupError::DuplicateHandle));
    // and an unnamed fourth handle (the strings handle at 2 of 4: index 3 nobody names)
    let mut head = hex(STARTUP_SPLIT_HEAD_HEX);
    head[28] = 9;
    assert_eq!(Startup::decode_head(&head, 4), Err(StartupError::BadIndex));
}

#[test]
fn startup_encoder_refuses_what_the_decoder_would() {
    // no count limit: 100,000 arguments encode (the strings go to a VMO)
    let s = Startup {
        args: fvv(vec![b"a".to_vec(); 100_000]),
        ..Startup::default()
    };
    assert!(matches!(s.encode(), Ok(Encoded::Split { .. })));
    let max = Startup {
        args: fvv(vec![vec![b'z'; 20_000]]),
        ..Startup::default()
    };
    assert!(Startup::decode(&enc(&max), 0).is_ok());
    // a head that does not fit one message
    let wide = Startup {
        namespace: fvn((0..244)
            .map(|i| (format!("/{}{i}", "a".repeat(4000)).into_bytes(), i))
            .collect()),
        ..Startup::default()
    };
    assert_eq!(wide.encode(), Err(StartupError::TooBig));
}

/// A small xorshift builds random startups; they round-trip through `encode`, `decode_head` and `with_strings`, and mutated bytes never panic.
#[test]
fn startup_seeded_random_round_trips_and_mutations_never_panic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let word = |rng: &mut Rng, max: u64| -> Vec<u8> {
        let n = rng.below(max) as usize;
        (0..n).map(|_| 1 + rng.below(255) as u8).collect()
    };
    for case in 0..10_000 {
        let nroles = rng.below(8) as usize;
        let nns = rng.below(6) as usize;
        let mut s = Startup::default();
        for i in 0..nns {
            let prefix = if i == 0 {
                b".".to_vec()
            } else {
                format!("/p{i}").into_bytes()
            };
            s.namespace.try_push((fv(&prefix), i as u32)).unwrap();
        }
        for i in 0..nroles {
            s.roles
                .try_push((Role::from_u32(1 + i as u32).unwrap(), (nns + i) as u32))
                .unwrap();
        }
        for _ in 0..rng.below(20) {
            s.args.try_push(fv(&word(&mut rng, 40))).unwrap();
        }
        for _ in 0..rng.below(20) {
            s.env.try_push(fv(&word(&mut rng, 40))).unwrap();
        }
        // sometimes enough to need the VMO
        if case % 50 == 0 {
            s.args.try_push(fv(&word(&mut rng, 100_000))).unwrap();
            s.args.try_push(fv(&[b'k'; 30_000])).unwrap();
        }
        let nh = nns + nroles;
        let e = s.encode().unwrap();
        let (bytes, back) = match &e {
            Encoded::Inline(b) => (b.to_vec(), Startup::decode(b, nh).unwrap()),
            Encoded::Split { head, strings } => {
                let h = Startup::decode_head(head, nh + 1).unwrap();
                (head.to_vec(), h.with_strings(strings).unwrap())
            }
        };
        assert_eq!(back, s, "case {case}");
        // mutate the head/message
        for _ in 0..3 {
            let mut m = bytes.clone();
            for _ in 0..1 + rng.below(3) {
                let i = rng.below(m.len() as u64) as usize;
                m[i] = rng.next() as u8;
            }
            if rng.below(4) == 0 {
                m.truncate(rng.below(m.len() as u64 + 1) as usize);
            }
            let nhm = rng.below(nh as u64 + 3) as usize;
            if let Ok(h) = Startup::decode_head(&m, nhm) {
                let tail = if h.strings_handle.is_some() {
                    &[][..]
                } else {
                    &m[h.head_len..]
                };
                let _ = h.with_strings(tail);
            }
            let _ = Startup::decode(&m, nhm);
        }
    }
}

#[test]
fn startup_mutation_fuzz_never_panics_and_round_trips_what_it_accepts() {
    let good = hex(STARTUP_HEX);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..20_000 {
        let mut b = good.clone();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(b.len() as u64) as usize;
            b[i] = rng.next() as u8;
        }
        if rng.below(4) == 0 {
            b.truncate(rng.below(b.len() as u64 + 1) as usize);
        }
        let nh = rng.below(6) as usize;
        if let Ok(s) = Startup::decode(&b, nh) {
            // whatever it accepts is canonical: encoding it gives back the same bytes
            assert_eq!(enc(&s), b);
        }
    }
}

// --- boot image ---

#[test]
fn bootimg_golden_bytes() {
    let table = hex("42 49 4d 47 02 00 00 00 \
         01 00 61 00 10 00 00 02 00 00 00 \
         02 00 62 63 00 20 00 00 03 00 00 00");
    let mut want = table.clone();
    want.resize(0x1000, 0);
    want.extend_from_slice(b"hi");
    want.resize(0x2000, 0);
    want.extend_from_slice(b"xyz");
    want.resize(0x3000, 0);
    let files: [(&[u8], &[u8]); 2] = [(b"a", b"hi"), (b"bc", b"xyz")];
    assert_eq!(bootimg::build(&files).unwrap().to_vec(), want);
    let entries = bootimg::parse(&want).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(bootimg::find(&want, &entries, b"a"), Some(&b"hi"[..]));
    assert_eq!(bootimg::find(&want, &entries, b"bc"), Some(&b"xyz"[..]));
    assert_eq!(bootimg::find(&want, &entries, b"zz"), None);
}

/// T307 (T29): every entry of a built image starts at a page boundary and every byte between the files is zero, so a page-granular VMO child
/// of one file's pages shows that file and zeros; an image with an entry at a 16-byte (not page) boundary, or with a non-zero byte between the
/// files, is refused.
#[test]
fn bootimg_entries_start_on_pages_and_the_gaps_are_zero() {
    let big = vec![0xa5u8; 5000];
    let page = vec![0x5au8; 4096];
    let files: [(&[u8], &[u8]); 5] = [
        (b"one", b"1"),
        (b"empty", b""),
        (b"big", &big),
        (b"page", &page),
        (b"dir/last", b"end"),
    ];
    let img = bootimg::build(&files).unwrap().to_vec();
    let entries = bootimg::parse(&img).unwrap();
    assert_eq!(img.len() % 4096, 0, "the image ends on a page");
    let mut owned = vec![false; img.len()];
    let table_end = 8 + entries.iter().map(|e| 10 + e.name.len()).sum::<usize>();
    owned[..table_end].fill(true);
    for (e, (name, data)) in entries.iter().zip(files.iter()) {
        assert_eq!(e.name, *name);
        assert_eq!(e.offset % 4096, 0, "{name:?} starts on a page");
        let (start, end) = (e.offset as usize, e.offset as usize + e.size as usize);
        assert_eq!(&img[start..end], *data);
        owned[start..end].fill(true);
        // the file's pages, rounded up, hold the file and zeros
        let rounded = bootimg::align_page(end).max(start);
        assert!(
            img[end..rounded].iter().all(|&b| b == 0),
            "{name:?}: its last page is zero past the file"
        );
    }
    for (i, b) in img.iter().enumerate() {
        assert!(owned[i] || *b == 0, "byte {i:#x} is no file's and not zero");
    }
    // a 16-aligned offset is refused (the old layout)
    let files2: [(&[u8], &[u8]); 2] = [(b"a", b"hi"), (b"bc", b"xyz")];
    let good = bootimg::build(&files2).unwrap().to_vec();
    let mut sixteen = good.clone();
    sixteen[11..15].copy_from_slice(&0x1010u32.to_le_bytes());
    assert_eq!(bootimg::parse(&sixteen), Err(BootImageError::BadOffset));
    assert_eq!(
        bootimg::parse_prefix(&sixteen[..64], sixteen.len()),
        Err(BootImageError::BadOffset)
    );
    // a non-zero byte between the files (or after the last) is refused
    for at in [0x40, 0x1002, 0x1fff, 0x2003, 0x2fff] {
        let mut dirty = good.clone();
        dirty[at] = 1;
        assert_eq!(
            bootimg::parse(&dirty),
            Err(BootImageError::BadPadding),
            "a byte at {at:#x}"
        );
    }
}

#[test]
fn bootimg_rejects_malformed_images() {
    let files: [(&[u8], &[u8]); 2] = [(b"a", b"hi"), (b"bc", b"xyz")];
    let good = bootimg::build(&files).unwrap().to_vec();
    let mut m = good.clone();
    m[0] = b'X';
    assert_eq!(bootimg::parse(&m), Err(BootImageError::BadMagic));
    for cut in 0..good.len() {
        // a truncated image is refused (0x2003 bytes is the end of the last file: the padding after
        // it is not required)
        if cut < 0x2003 {
            assert!(bootimg::parse(&good[..cut]).is_err(), "cut at {cut}");
        }
    }
    // offset pointing into the table (page aligned, before its end)
    let mut o = good.clone();
    o[11..15].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(bootimg::parse(&o), Err(BootImageError::BadExtent));
    // an offset that is not on a page
    let mut u = good.clone();
    u[11] = 8;
    assert_eq!(bootimg::parse(&u), Err(BootImageError::BadOffset));
    // size past the end
    let mut s = good.clone();
    s[15..19].copy_from_slice(&0x3000u32.to_le_bytes());
    assert_eq!(bootimg::parse(&s), Err(BootImageError::BadExtent));
    // duplicate names
    // (the builder refuses them now, so make the bytes: rename the second entry "b" to "a")
    let two: [(&[u8], &[u8]); 2] = [(b"a", b"1"), (b"b", b"2")];
    let mut d = bootimg::build(&two).unwrap().to_vec();
    d[21] = b'a';
    assert_eq!(bootimg::parse(&d), Err(BootImageError::DuplicateName));
    // empty name
    let empty: [(&[u8], &[u8]); 1] = [(b"", b"1")];
    assert_eq!(bootimg::build(&empty), Err(BootImageError::BadName));
    // a count that is wrong (KLIM4: there is no count of entries of its own, the table's bytes bound it): the entries it names are not there
    let mut c = good.clone();
    c[5] = 1;
    assert!(bootimg::parse(&c).is_err());
}

/// KLIM4 (OD407 (4)): the boot image has no entry cap (it was 256): 5,000 entries build and parse, in sorted-name time (the duplicate and conflict checks
/// sort, they do not compare every pair), and a duplicate or a name that is also a directory is still found among them.
#[test]
fn a_boot_image_of_5000_entries_parses() {
    let names: Vec<Vec<u8>> = (0..5000)
        .map(|i| format!("bin/p{i:05}").into_bytes())
        .collect();
    let files: Vec<(&[u8], &[u8])> = names.iter().map(|n| (n.as_slice(), &b"x"[..])).collect();
    let img = bootimg::build(&files).unwrap().to_vec();
    let entries = bootimg::parse(&img).unwrap();
    assert_eq!(entries.len(), 5000);
    assert_eq!(
        bootimg::find(&img, &entries, b"bin/p04999"),
        Some(&b"x"[..])
    );
    // a duplicate at the far end, and a conflict between two names far apart in the table
    let mut dup = files.clone();
    dup.push((names[17].as_slice(), &b"y"[..]));
    assert_eq!(bootimg::build(&dup), Err(BootImageError::DuplicateName));
    let mut clash = files.clone();
    clash.push((b"bin/p00042/x", &b"y"[..]));
    assert_eq!(bootimg::build(&clash), Err(BootImageError::Conflict));
    let mut dir_first = files.clone();
    dir_first.insert(0, (b"zz/a", &b"y"[..]));
    dir_first.push((b"zz", &b"y"[..]));
    assert_eq!(bootimg::build(&dir_first), Err(BootImageError::Conflict));
}

/// A `count` that the table's bytes cannot hold is `Truncated` before anything is allocated for it: a header that names 4 billion entries costs nothing.
#[test]
fn a_count_the_length_cannot_hold_is_truncated_with_no_allocation() {
    for count in [1u32, 2, 1000, u32::MAX] {
        let mut img = b"BIMG".to_vec();
        img.extend_from_slice(&count.to_le_bytes());
        assert_eq!(
            bootimg::parse(&img),
            Err(BootImageError::Truncated),
            "{count}"
        );
        assert_eq!(
            bootimg::parse_prefix(&img, usize::MAX),
            Err(BootImageError::Truncated),
            "{count}"
        );
    }
}

#[test]
fn bootimg_fuzz_never_panics() {
    let files: [(&[u8], &[u8]); 3] = [(b"init", b"\x7fELF.."), (b"cat", b"c"), (b"x/y", b"zz")];
    let good = bootimg::build(&files).unwrap().to_vec();
    let mut rng = Rng(77);
    for _ in 0..20_000 {
        let mut b = good.clone();
        for _ in 0..1 + rng.below(3) {
            let i = rng.below(b.len() as u64) as usize;
            b[i] = rng.next() as u8;
        }
        if let Ok(entries) = bootimg::parse(&b) {
            for e in &entries {
                assert!(bootimg::find(&b, &entries, e.name).is_some());
            }
        }
    }
}

// --- file protocol ---

#[test]
fn file_request_and_reply_golden_bytes() {
    let req = Request {
        txid: 7,
        op: file::op::READ,
        flags: 0,
        rights: 1,
        a: 16,
        b: 100,
        payload: b"",
    };
    let want = hex("07 00 00 00  0a 00  00 00  01 00 00 00 \
         10 00 00 00 00 00 00 00  64 00 00 00 00 00 00 00  00 00 00 00");
    assert_eq!(want.len(), 32);
    assert_eq!(req.encode().unwrap(), want);
    assert_eq!(file::decode_request(&want).unwrap(), req);
    let rep = Reply {
        txid: 7,
        status: file::status::NOT_FOUND,
        a: 5,
        payload: b"ok",
    };
    let want = hex("07 00 00 00  9c ff ff ff  05 00 00 00 00 00 00 00  02 00 00 00  6f 6b");
    assert_eq!(rep.encode().unwrap(), want);
    assert_eq!(file::decode_reply(&want).unwrap(), rep);
}

#[test]
fn file_framing_errors() {
    let req = Request {
        txid: 1,
        op: file::op::WRITE,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: b"abc",
    };
    let good = req.encode().unwrap().to_vec();
    assert_eq!(file::decode_request(&good[..31]), Err(FrameError::TooShort));
    let mut long = good.clone();
    long.push(0);
    assert_eq!(file::decode_request(&long), Err(FrameError::BadLength));
    assert_eq!(
        file::decode_request(&good[..good.len() - 1]),
        Err(FrameError::BadLength)
    );
    assert_eq!(
        file::decode_request(&vec![0u8; file::MAX_MESSAGE + 1]),
        Err(FrameError::TooBig)
    );
    assert_eq!(file::peek_txid(&good[..4]), Some(1));
    assert_eq!(file::peek_txid(&good[..3]), None);
    assert_eq!(file::op::handles(file::op::OPEN), Some(1));
    assert_eq!(file::op::handles(file::op::READ), Some(0));
    // the lock operations (STR13): the ones that carry a channel end for the wait or for an owner say so, and an unknown one is still unknown
    use file::op;
    assert_eq!(op::handles(op::LOCK_OWNER), Some(1));
    assert_eq!(op::handles(op::LOCK_WAIT), Some(1));
    for o in [op::LOCK, op::UNLOCK, op::TESTLOCK, op::LOCK_CANCEL] {
        assert_eq!(op::handles(o), Some(0));
        assert!(
            !op::is_directory_op(o),
            "a lock operation belongs to a file"
        );
    }
    assert_eq!(op::handles(op::LOCK_RIGHTS), Some(1));
    assert_eq!(op::handles(42), None);
    assert_eq!(file::op::handles(99), None);
}

#[test]
fn the_socket_node_operations_status_and_operand_are_pinned() {
    assert_eq!(
        file::OPEN_NODE,
        1,
        "the b word of an OPEN for the node itself"
    );
    use file::{op, sock};
    // (SKT6, OD434: S4-SPEC section 7, as amended 2026-12-20 (fourth); the numbers are `proto::file`'s)
    assert_eq!((op::MKSOCK, op::CONNSOCK), (39, 40));
    assert_eq!(file::status::IS_SOCKET, -123);
    // a bind carries the write end of the socket's channel and a connect none; both are a directory's
    assert_eq!(op::handles(op::MKSOCK), Some(1));
    assert_eq!(op::handles(op::CONNSOCK), Some(0));
    assert!(op::is_directory_op(op::MKSOCK) && op::is_directory_op(op::CONNSOCK));
    assert!(!op::is_lock_op(op::MKSOCK) && !op::is_lock_op(op::CONNSOCK));
    // the operand: the type in the low byte, the flags in the next, nothing above
    assert_eq!((sock::STREAM, sock::DATAGRAM, sock::SEQPACKET), (1, 2, 3));
    assert_eq!(sock::operand(sock::SEQPACKET, sock::WITH_OWNER), 0x0103);
    assert_eq!(sock::decode_operand(0x0103), Some((3, sock::WITH_OWNER)));
    assert_eq!(sock::decode_operand(1), Some((1, 0)));
    for bad in [0, 4, 0x0201, 0x1_0001, u64::MAX] {
        assert_eq!(sock::decode_operand(bad), None, "{bad:#x}");
    }
    // a directory entry of kind 4 packs and unpacks as a socket, and is neither a directory nor a link
    let e = DirEntry {
        id: 9,
        is_dir: false,
        is_link: false,
        is_socket: true,
        name: b"s",
    };
    let (bytes, n) = file::encode_entries(&[e], 100).unwrap();
    assert_eq!(
        (n, bytes.to_vec()),
        (1, hex("04  09 00 00 00 00 00 00 00  01 00  73"))
    );
    assert_eq!(dec_entries(&bytes).unwrap(), vec![e]);
    let mut out = FVec::new();
    assert_eq!(file::push_entry_kind(&mut out, 100, 4, 9, b"s"), Ok(true));
    assert_eq!(out.to_vec(), bytes.to_vec());
    assert!(dec_entries(&hex("05  00 00 00 00 00 00 00 00  01 00  73")).is_err());
}

#[test]
fn path_validation() {
    use PathError::*;
    assert_eq!(sp(b"a"), Ok(vec![&b"a"[..]]));
    assert_eq!(sp(b"a/b/c"), Ok(vec![&b"a"[..], b"b", b"c"]));
    assert_eq!(sp(b""), Err(Malformed));
    assert_eq!(sp(b"/a"), Err(Malformed), "a leading slash");
    assert_eq!(sp(b"a/"), Err(Malformed), "a trailing slash");
    assert_eq!(sp(b"a//b"), Err(Malformed));
    assert_eq!(sp(b"a\0b"), Err(Malformed));
    // names are UTF-8 without control characters (FS-SPEC F6)
    assert_eq!(sp(b"caf\xc3\xa9/x"), Ok(vec![&b"caf\xc3\xa9"[..], b"x"]));
    assert_eq!(sp(b"a\xffb"), Err(BadEncoding), "not UTF-8");
    assert_eq!(
        sp(b"ok/\xed\xa0\x80"),
        Err(BadEncoding),
        "a surrogate in the second component"
    );
    assert_eq!(sp(b"a\nb"), Err(BadEncoding), "a control character");
    assert_eq!(sp(b"x\xc2\x85"), Err(BadEncoding), "a C1 control (NEL)");
    assert_eq!(file::path_status(BadEncoding), file::status::BAD_NAME);
    assert_eq!(file::path_status(Dots), file::status::BAD_REQUEST);
    assert_eq!(sp(b".."), Err(Dots));
    assert_eq!(sp(b"a/../b"), Err(Dots), "no parent, ever");
    assert_eq!(sp(b"./a"), Err(Dots));
    assert_eq!(sp(&vec![b'x'; 256]), Err(TooLong));
    assert!(sp(&vec![b'x'; 255]).is_ok());
    // IOL1: no count of components and no length of the whole; the message bounds a path on the wire
    assert_eq!(file::path_status(TooLong), file::status::NAME_TOO_LONG);
    let deep = vec!["a"; 2000].join("/");
    assert_eq!(sp(deep.as_bytes()).unwrap().len(), 2000);
    let long = vec!["abcdefgh"; 3555].join("/"); // 31,994 bytes
    assert!(long.len() > 31_000 && sp(long.as_bytes()).is_ok());
}

#[test]
fn directory_entries_pack_and_unpack() {
    let es = vec![
        DirEntry {
            id: 7,
            is_dir: true,
            is_link: false,
            is_socket: false,
            name: b"sub",
        },
        DirEntry {
            id: 0x0102_0304_0506_0708,
            is_dir: false,
            is_link: false,
            is_socket: false,
            name: b"a.txt",
        },
        DirEntry {
            id: 0,
            is_dir: false,
            is_link: true,
            is_socket: false,
            name: b"l",
        },
    ];
    let (bytes, n) = file::encode_entries(&es, 1000).unwrap();
    assert_eq!(n, 3);
    assert_eq!(
        bytes,
        hex("02  07 00 00 00 00 00 00 00  03 00  73 75 62
             01  08 07 06 05 04 03 02 01  05 00  61 2e 74 78 74
             03  00 00 00 00 00 00 00 00  01 00  6c")
    );
    assert_eq!(dec_entries(&bytes).unwrap(), es);
    let (b2, n2) = file::encode_entries(&es[..2], 16).unwrap();
    assert_eq!(n2, 1, "only what fits");
    assert_eq!(b2.len(), 14);
    let id = "00 00 00 00 00 00 00 00";
    assert!(
        dec_entries(&hex(&format!("05 {id} 01 00 61"))).is_err(),
        "unknown kind (4 is a socket node, SKT6)"
    );
    assert!(
        dec_entries(&hex(&format!("01 {id} 05 00 61"))).is_err(),
        "short name"
    );
    assert!(
        dec_entries(&hex(&format!("01 {id} 02 00 2e 2e"))).is_err(),
        "dotdot"
    );
}

// --- launcher and console ---

#[test]
fn launch_golden_and_errors() {
    let sp = Spawn {
        bound: false,
        in_job: false,
        txid: 1,
        image_offset: 0x10,
        image_len: 0x100,
        processes: 0,
        startup: b"ab",
    };
    let want = hex("01 00 00 00  01 00  00 00  10 00 00 00 00 00 00 00 \
         00 01 00 00 00 00 00 00  02 00 00 00  61 62");
    assert_eq!(want.len(), 30);
    assert_eq!(sp.encode().unwrap(), want);
    assert_eq!(launch::decode_spawn(&want).unwrap(), sp);
    assert_eq!(
        launch::decode_spawn(&want[..27]),
        Err(LaunchError::TooShort)
    );
    assert_eq!(
        launch::decode_spawn(&want[..29]),
        Err(LaunchError::BadLength)
    );
    // SGN9: op 3 is a program in the job the request carries
    let mut in_job = want.clone();
    in_job[4] = 3;
    assert_eq!(launch::decode_spawn(&in_job).map(|s| s.in_job), Ok(true));
    let mut bad_op = want.clone();
    bad_op[4] = 4;
    assert_eq!(launch::decode_spawn(&bad_op), Err(LaunchError::BadOp));
    // OD247: the two bytes that were reserved carry the program's process allowance (0: the default, 256)
    let with = Spawn {
        bound: false,
        in_job: false,
        processes: 16,
        ..sp.clone()
    };
    let mut wp = want.clone();
    wp[6] = 16;
    assert_eq!(with.encode().unwrap(), wp);
    assert_eq!(launch::decode_spawn(&wp).unwrap(), with);
    let mut zero = want.clone();
    zero[16..24].fill(0);
    assert_eq!(launch::decode_spawn(&zero), Err(LaunchError::BadImage));
    // KLIM4: the image has no size of its own (it was 4 MiB): the launcher checks the extent against the VMO; 8 GiB encodes and decodes
    let mut huge = want.clone();
    huge[16..24].copy_from_slice(&(1u64 << 33).to_le_bytes());
    assert_eq!(launch::decode_spawn(&huge).unwrap().image_len, 1 << 33);
    let big_image = Spawn {
        bound: false,
        in_job: false,
        image_len: 1 << 33,
        ..with.clone()
    };
    let enc = big_image.encode().unwrap();
    assert_eq!(launch::decode_spawn(&enc).unwrap(), big_image);
    let mut wrap = want.clone();
    wrap[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(
        launch::decode_spawn(&wrap),
        Err(LaunchError::BadImage),
        "offset + len overflows"
    );
    let mut big = want.clone();
    big[24..28].copy_from_slice(&(proto::startup::MAX_BYTES as u32 + 1).to_le_bytes());
    assert_eq!(launch::decode_spawn(&big), Err(LaunchError::BadStartup));
    assert_eq!(
        launch::decode_reply(&launch::encode_reply(9, -108).unwrap()),
        Some((9, -108))
    );
    assert_eq!(launch::decode_reply(&[0u8; 7]), None);
    assert_eq!(launch::MAX_HANDLES, 253);
    // AVR4: the reply, golden (txid 9, status -108, version 3), and what is refused
    assert_eq!(
        launch::encode_reply(9, -108).unwrap().to_vec(),
        hex("09 00 00 00 94 ff ff ff 03 00 00 00 00 00 00 00")
    );
    assert_eq!(
        launch::encode_reply(0x0102_0304, 0).unwrap().to_vec(),
        hex("04 03 02 01 00 00 00 00 03 00 00 00 00 00 00 00")
    );
    assert_eq!(
        launch::decode_reply(&hex("04 03 02 01 00 00 00 00 03 00 00 00 00 00 00 00")),
        Some((0x0102_0304, 0))
    );
    // the old reply (`txid, status`, eight bytes) is refused, as is any other version or length
    assert_eq!(launch::decode_reply(&hex("09 00 00 00 94 ff ff ff")), None);
    assert_eq!(
        launch::decode_reply(&hex("09 00 00 00 94 ff ff ff 02 00 00 00 00 00 00 00")),
        None
    );
    assert_eq!(
        launch::decode_reply(&hex("09 00 00 00 94 ff ff ff 04 00 00 00 00 00 00 00")),
        None
    );
    assert_eq!(
        launch::decode_reply(&hex("09 00 00 00 94 ff ff ff 03 00 00 00 00 00 00 00 00")),
        None
    );
    // success carries the process and the program's job; a refusal none
    assert_eq!(launch::reply_handles(0), 2);
    assert_eq!(launch::reply_handles(-108), 0);
    assert_eq!(launch::reply_handles(3), 0);
}

#[test]
fn console_control_golden_and_errors() {
    assert_eq!(
        console::encode(5, Control::SetForeground).unwrap(),
        hex("05 00 00 00 01 00 00 00")
    );
    assert_eq!(
        console::encode(5, Control::ClearForeground).unwrap(),
        hex("05 00 00 00 02 00 00 00")
    );
    let set = hex("05 00 00 00 01 00 00 00");
    let clear = hex("05 00 00 00 02 00 00 00");
    assert_eq!(console::decode(&set, 1), Ok((5, Control::SetForeground)));
    assert_eq!(console::decode(&set, 253), Ok((5, Control::SetForeground)));
    assert_eq!(console::decode(&set, 0), Err(ControlError::BadHandles));
    assert_eq!(console::decode(&set, 254), Err(ControlError::BadHandles));
    assert_eq!(
        console::decode(&clear, 0),
        Ok((5, Control::ClearForeground))
    );
    assert_eq!(console::decode(&clear, 1), Err(ControlError::BadHandles));
    assert_eq!(console::decode(&set[..7], 1), Err(ControlError::TooShort));
    assert_eq!(
        console::encode(5, Control::AddForeground).unwrap(),
        hex("05 00 00 00 09 00 00 00")
    );
    assert_eq!(
        console::decode(&hex("05 00 00 00 09 00 00 00"), 1),
        Ok((5, Control::AddForeground))
    );
    assert_eq!(
        console::decode(&hex("05 00 00 00 0a 00 00 00"), 1),
        Err(ControlError::BadOp)
    );
    assert_eq!(
        console::decode(&hex("05 00 00 00 01 00 01 00"), 1),
        Err(ControlError::BadOp)
    );
}

#[test]
fn request_fuzz_never_panics() {
    let req = Request {
        txid: 3,
        op: file::op::OPEN,
        flags: 1,
        rights: 3,
        a: 0,
        b: 0,
        payload: b"dir/file",
    };
    let good = req.encode().unwrap().to_vec();
    let mut rng = Rng(4242);
    for _ in 0..20_000 {
        let mut b = good.clone();
        for _ in 0..1 + rng.below(3) {
            let i = rng.below(b.len() as u64) as usize;
            b[i] = rng.next() as u8;
        }
        b.truncate(rng.below(b.len() as u64 + 1) as usize);
        if let Ok(r) = file::decode_request(&b) {
            let _ = sp(r.payload);
            let _ = file::op::handles(r.op);
        }
        let _ = file::decode_reply(&b);
        let _ = dec_entries(&b);
        let _ = launch::decode_spawn(&b);
        let _ = console::decode(&b, 1);
    }
}

// ---- S9: stream endpoints (S9-SPEC 8) ----

mod streams {
    use proto::net::{self as pn, EpEvent, EpRequest, OpenKind};

    #[test]
    fn open_kinds_are_classified() {
        assert_eq!(pn::classify_open_kind(pn::kind::UDP), OpenKind::Udp);
        assert_eq!(
            pn::classify_open_kind(pn::kind::ICMP_ECHO),
            OpenKind::IcmpEcho
        );
        assert_eq!(pn::classify_open_kind(3), OpenKind::TcpStream);
        assert_eq!(pn::classify_open_kind(4), OpenKind::TcpListener);
        for k in [0u16, 5, 6, 255, 256, 0xffff] {
            assert_eq!(pn::classify_open_kind(k), OpenKind::Invalid, "{k}");
        }
    }

    #[test]
    fn stream_values_are_the_documented_numbers() {
        assert_eq!(
            [
                pn::status::CONN_REFUSED,
                pn::status::TIMED_OUT,
                pn::status::CONN_RESET,
                pn::status::NOT_CONNECTED,
                pn::status::ALREADY_CONNECTED,
                pn::status::HOST_UNREACHABLE,
                pn::status::BAD_HANDLE
            ],
            [10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(
            [
                pn::ep::CONNECT,
                pn::ep::ABORT,
                pn::ep::SET_OPTION,
                pn::ep::ACCEPT
            ],
            [16, 17, 18, 19]
        );
        // SKT2: the notices of posted accepts are retired, and the bit on the listener and the new status take their own numbers
        assert_eq!(pn::LISTENER_WAITING, 1 << 24);
        assert_eq!(pn::LISTENER_SHUT, 1 << 25);
        assert_eq!(pn::status::NONE_WAITING, 19);
        assert_eq!(pn::status::NOT_LISTENING, 20);
        // SKT1: a stream's state is five user bits of the client's socket end (S9-SPEC 8.5, as amended on 2026-12-20), and the two new ops follow `Accept`
        assert_eq!(
            [
                pn::bits::CONNECTED,
                pn::bits::CONNECT_FAILED,
                pn::bits::FIN,
                pn::bits::RESET,
                pn::bits::DRAINED
            ],
            [1 << 24, 1 << 25, 1 << 26, 1 << 27, 1 << 28]
        );
        assert_eq!([pn::ep::QUERY, pn::ep::WATCH_DRAIN], [20, 21]);
        assert_eq!(pn::oflags::NODELAY, 4);
        // no S8 value was disturbed
        assert_eq!(
            [
                pn::ep::SEND_UDP,
                pn::ep::SEND_ECHO,
                pn::ep::RECV,
                pn::ep::ECHO_REPLY,
                pn::ep::NOTICE
            ],
            [1, 2, 0x81, 0x82, 0x83]
        );
    }

    /// OD442 (4): the numbers of the retired notices and of the notice op that carried them are never taken again: no op of either direction, no
    /// notice code and no bit of a stream takes one, and the live ones do not collide with the retired.
    #[test]
    fn retired_numbers_are_never_reused() {
        let retired = [
            pn::retired::NOTICE_CONNECTED,
            pn::retired::NOTICE_CONNECT_FAILED,
            pn::retired::NOTICE_PEER_FIN,
            pn::retired::NOTICE_RESET,
            pn::retired::NOTICE_ACCEPTED,
            pn::retired::NOTICE_ACCEPT_STARVED,
            pn::retired::NOTICE_ROOM,
            pn::retired::NOTICE_QUEUED,
        ];
        assert_eq!(retired, [16, 17, 18, 19, 20, 21, 22, 23]);
        assert_eq!(pn::retired::OP_CONN_INFO, 0x84);
        let live_codes = [
            pn::notice::SEND_FAILED,
            pn::notice::LINK_DOWN,
            pn::notice::LINK_UP,
        ];
        for r in retired {
            assert!(!live_codes.contains(&r), "notice code {r} is retired");
        }
        // the ops a client sends: `CONNECT` is a call now and keeps its number; `Connected`'s old notice number (16) is not an op of the stack either
        for op in [
            pn::ep::SEND_UDP,
            pn::ep::SEND_ECHO,
            pn::ep::CONNECT,
            pn::ep::ABORT,
            pn::ep::SET_OPTION,
            pn::ep::ACCEPT,
            pn::ep::QUERY,
            pn::ep::WATCH_DRAIN,
        ] {
            assert!(op != pn::retired::OP_CONN_INFO, "op {op:#x}");
        }
        // a notice message with a retired code is still a well-formed `Notice` on the wire (the decoder does not know codes), and a request never has one
        for r in retired {
            let n = pn::encode_notice(r, 0, 0).unwrap();
            assert!(pn::decode_ep_request(&n).is_none());
        }
    }

    /// The retired codes are held against the source, not a list in the test: every constant of the `notice` module (and of every module that is a
    /// numbering of the stack's messages: `ep`, `notice`, `kind`, `option`) is read out of `proto/src/net.rs`, and none but `retired`'s has a retired value, so a
    /// new notice that takes 16, 18 or 19 fails here whoever adds it and whatever list they remember to update.
    #[test]
    fn no_constant_of_the_wire_takes_a_retired_notice_number() {
        let src = include_str!("../src/net.rs");
        let (mut module, mut depth) = (Vec::<(String, i32)>::new(), 0i32);
        let mut seen = 0;
        for line in src.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("pub mod ") {
                if let Some(name) = rest.strip_suffix(" {") {
                    module.push((name.to_string(), depth));
                }
            }
            if let Some(rest) = t.strip_prefix("pub const ") {
                let name = rest.split(':').next().unwrap_or("").trim();
                let value = rest
                    .split('=')
                    .nth(1)
                    .map(|v| v.trim().trim_end_matches(';').trim());
                let in_mod = module.last().map(|m| m.0.as_str()).unwrap_or("");
                if let Some(v) = value.and_then(|v| v.parse::<u32>().ok()) {
                    if in_mod == "notice" {
                        seen += 1;
                        assert!(
                            !(16..=23).contains(&v),
                            "notice::{name} = {v} takes a retired number"
                        );
                    }
                }
            }
            depth += t.matches('{').count() as i32 - t.matches('}').count() as i32;
            while module.last().is_some_and(|m| depth <= m.1) {
                module.pop();
            }
        }
        assert!(seen >= 3, "the scan found the notice constants ({seen})");
    }

    #[test]
    fn query_and_its_reply_match_their_goldens() {
        assert_eq!(pn::encode_query(false).unwrap(), [20, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(pn::encode_query(true).unwrap(), [20, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(
            pn::decode_ep_request(&pn::encode_query(true).unwrap()),
            Some(EpRequest::Query { take_error: true })
        );
        assert_eq!(
            pn::decode_ep_request(&pn::encode_query(false).unwrap()),
            Some(EpRequest::Query { take_error: false })
        );
        // (any other flag is refused, never half-read)
        assert_eq!(pn::decode_ep_request(&[20, 0, 0, 0, 2, 0, 0, 0]), None);
        assert_eq!(pn::decode_ep_request(&[20, 0, 0, 0]), None);
        // SKT5: `ConnectUdp` and the error bit of a UDP endpoint's channel
        assert_eq!(pn::ep::CONNECT_UDP, 22);
        assert_eq!(pn::udp_bits::ERROR, 1 << 24);
        assert_eq!(
            pn::encode_connect_udp(Some(([10, 0, 2, 2], 53))).unwrap(),
            [22, 0, 0, 0, 10, 0, 2, 2, 53, 0, 0, 0]
        );
        assert_eq!(
            pn::encode_connect_udp(None).unwrap(),
            [22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]
        );
        for peer in [Some(([10, 0, 2, 2], 53)), Some(([0; 4], 0)), None] {
            assert_eq!(
                pn::decode_ep_request(&pn::encode_connect_udp(peer).unwrap()),
                Some(EpRequest::ConnectUdp { peer })
            );
        }
        // (a disconnect names no address; an unknown flag, a short or a long message is refused, never half-read)
        assert_eq!(
            pn::decode_ep_request(&[22, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0]),
            None
        );
        assert_eq!(
            pn::decode_ep_request(&[22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0]),
            None
        );
        assert_eq!(pn::decode_ep_request(&[22, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(
            pn::decode_ep_request(&[22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        assert_eq!(pn::encode_watch_drain().unwrap(), [21, 0, 0, 0]);
        assert_eq!(
            pn::decode_ep_request(&pn::encode_watch_drain().unwrap()),
            Some(EpRequest::WatchDrain)
        );
        let q = pn::QueryReply {
            state: pn::query_state::ESTABLISHED,
            nodelay: true,
            linger_abort: false,
            local: ([10, 0, 2, 15], 40000),
            remote: ([10, 0, 2, 2], 80),
            snd_buf: 4096,
            rcv_buf: 8192,
            error: pn::status::CONN_RESET,
            unacked: 300,
            unsent: 100,
        };
        let b = pn::encode_query_reply(&q).unwrap();
        assert_eq!(
            b,
            [
                2, 1, 0, 0, 10, 0, 2, 15, 0x40, 0x9c, 80, 0, 10, 0, 2, 2, 0, 0x10, 0, 0, 0, 0x20,
                0, 0, 12, 0, 0, 0, 0x2c, 1, 0, 0, 100, 0, 0, 0
            ]
        );
        assert_eq!(pn::decode_query_reply(&b), Some(q));
        // total over every truncation and bit flip: a wrong length or a stray flag is refused
        for n in 0..b.len() {
            assert_eq!(pn::decode_query_reply(&b[..n]), None);
        }
        let mut x = b.to_vec();
        x[1] = 4;
        assert_eq!(pn::decode_query_reply(&x), None);
        // (the bytes not yet sent are part of the bytes not yet acknowledged)
        let mut x = b.to_vec();
        x[32] = 0x2d;
        x[33] = 1;
        assert_eq!(pn::decode_query_reply(&x), None);
        let r = pn::encode_ep_reply(-3, &b).unwrap();
        assert_eq!(pn::decode_ep_reply(&r), Some((-3, &b[..])));
        assert_eq!(pn::decode_ep_reply(&[1, 2]), None);
    }

    #[test]
    fn requests_round_trip_and_match_their_goldens() {
        let c = pn::encode_connect([10, 0, 2, 2], 8080, 16384, 32768).unwrap();
        assert_eq!(
            c,
            [16, 0, 0, 0, 10, 0, 2, 2, 0x90, 0x1f, 0, 0, 0, 0x40, 0, 0, 0, 0x80, 0, 0]
        );
        assert_eq!(
            pn::decode_ep_request(&c),
            Some(EpRequest::Connect {
                dst: [10, 0, 2, 2],
                port: 8080,
                snd_buf: 16384,
                rcv_buf: 32768
            })
        );
        assert_eq!(pn::encode_abort().unwrap(), [17, 0, 0, 0]);
        assert_eq!(
            pn::decode_ep_request(&pn::encode_abort().unwrap()),
            Some(EpRequest::Abort)
        );
        let o = pn::encode_set_option(pn::option::NODELAY, 1).unwrap();
        assert_eq!(o, [18, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);
        // Abort and SetOption are calls (S9-SPEC 8.2, amendment 2026-12-26 (seventh)): answered at once with `status i32 | body`, and the body is empty. A stream's
        // endpoint channel carries calls and answers and nothing else.
        assert_eq!(
            pn::encode_ep_reply(pn::status::OK, &[]).unwrap(),
            [0, 0, 0, 0]
        );
        assert_eq!(pn::decode_ep_reply(&[0, 0, 0, 0]), Some((0, &[][..])));
        assert_eq!(
            pn::encode_ep_reply(pn::status::BAD_REQUEST, &[]).unwrap(),
            [1, 0, 0, 0]
        );
        assert_eq!(pn::decode_ep_reply(&[1, 0, 0, 0]), Some((1, &[][..])));
        // the options the stack keeps, and the ones it refuses with BAD_REQUEST
        for (opt, v, ok) in [
            (pn::option::NODELAY, 0, true),
            (pn::option::NODELAY, 1, true),
            (pn::option::NODELAY, 2, false),
            (pn::option::LINGER_ABORT, 1, true),
            (pn::option::LINGER_ABORT, 7, false),
            (pn::option::SND_BUF, 0, true),
            (pn::option::SND_BUF, pn::limits::BUF_MIN, true),
            (pn::option::RCV_BUF, pn::limits::BUF_SET_MAX, true),
            (pn::option::SND_BUF, pn::limits::BUF_MIN - 1, false),
            (pn::option::RCV_BUF, pn::limits::BUF_SET_MAX + 1, false),
            (0, 0, false),
            (5, 1, false),
            (99, 1, false),
        ] {
            assert_eq!(pn::option_valid(opt, v), ok, "option {opt} value {v}");
        }
        assert_eq!(
            pn::decode_ep_request(&o),
            Some(EpRequest::SetOption {
                option: 1,
                value: 1
            })
        );
        let a = pn::encode_accept(0, 0).unwrap();
        assert_eq!(a, [19, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            pn::decode_ep_request(&a),
            Some(EpRequest::Accept {
                snd_buf: 0,
                rcv_buf: 0
            })
        );
        // the reply to it: two addresses (local, then remote)
        let body = pn::encode_accept_reply(([10, 0, 2, 15], 80), ([10, 0, 2, 2], 51234)).unwrap();
        assert_eq!(body.len(), pn::ACCEPT_REPLY_LEN);
        assert_eq!(
            pn::decode_accept_reply(&body),
            Some((([10, 0, 2, 15], 80), ([10, 0, 2, 2], 51234)))
        );
        assert_eq!(pn::decode_accept_reply(&body[..body.len() - 1]), None);
    }

    #[test]
    fn the_stream_messages_are_total_over_every_truncation_and_bit_flip() {
        let msgs = [
            pn::encode_connect([1, 2, 3, 4], 5, 6, 7).unwrap(),
            pn::encode_abort().unwrap(),
            pn::encode_set_option(1, 1).unwrap(),
            pn::encode_query(true).unwrap(),
            pn::encode_watch_drain().unwrap(),
            pn::encode_accept(2, 3).unwrap(),
        ];
        for m in &msgs {
            for n in 0..=m.len() {
                let _ = pn::decode_ep_request(&m[..n]);
                let _ = pn::decode_ep_event(&m[..n]);
            }
            for i in 0..m.len() {
                for bit in 0..8 {
                    let mut x = m.to_vec();
                    x[i] ^= 1 << bit;
                    let _ = pn::decode_ep_request(&x);
                    let _ = pn::decode_ep_event(&x);
                }
            }
        }
        // a wrong length or a non-zero pad is refused, never half-read
        let mut c = pn::encode_connect([1, 2, 3, 4], 5, 6, 7).unwrap().to_vec();
        c.push(0);
        assert_eq!(pn::decode_ep_request(&c), None);
        let mut c = pn::encode_connect([1, 2, 3, 4], 5, 6, 7).unwrap();
        c[2] = 1;
        assert_eq!(pn::decode_ep_request(&c), None);
        assert_eq!(pn::decode_ep_request(&[16, 0, 0, 0]), None);
    }

    #[test]
    fn notices_and_replies_with_stream_codes_decode() {
        for code in [1u16, 2, 3, 16, 17, 20] {
            let b = pn::encode_notice(code, 5, 6).unwrap();
            assert_eq!(
                pn::decode_ep_event(&b),
                Some(EpEvent::Notice {
                    code,
                    cookie: 5,
                    detail: 6
                })
            );
        }
        for s in 10..=16 {
            assert_eq!(
                pn::decode_reply(&pn::encode_reply(9, s, &[]).unwrap()),
                Some((9, s, &[][..]))
            );
        }
    }

    #[test]
    fn stream_limits_are_the_documented_ones() {
        // Linux's sysctls (tcp_wmem, tcp_rmem, wmem_max, rmem_max)
        assert_eq!(pn::limits::SND_BUF_DEFAULT, 16_384);
        assert_eq!(pn::limits::RCV_BUF_DEFAULT, 131_072);
        assert_eq!(pn::limits::BUF_MIN, 4096);
        assert_eq!(pn::limits::BUF_SET_MAX, 212_992);
        assert_eq!(pn::limits::SND_BUF_AUTO_MAX, 4_194_304);
        assert_eq!(pn::limits::RCV_BUF_AUTO_MAX, 6_291_456);
        // NLIM3: Linux's `net.core.somaxconn`; a listener's backlog is clamped to it
        assert_eq!(pn::limits::SOMAXCONN, 4096);
        // a memory refusal is its own status (the stack's heap), neither the pool being full nor an account's limit
        assert_eq!(pn::status::NO_MEMORY, 17);
        assert_eq!(pn::status::ABORTED, 18);
        assert_eq!(
            pn::decode_reply(&pn::encode_reply(9, pn::status::NO_MEMORY, &[]).unwrap()),
            Some((9, 17, &[][..]))
        );
    }
}

// --- attributes, queries and symlinks (FS-SPEC 9.1): goldens worked out by hand from the field lists in `proto::file` ---

#[test]
fn attribute_and_index_payload_goldens() {
    // ty 2 (U64), name "age" (len 3), value 7 as 8 little-endian bytes
    let p = file::encode_attr_set(2, b"age", &7u64.to_le_bytes())
        .unwrap()
        .to_vec();
    assert_eq!(p, hex("02 03 00 61 67 65 07 00 00 00 00 00 00 00"));
    assert_eq!(
        file::decode_attr_set(&p),
        Ok((2, &b"age"[..], &7u64.to_le_bytes()[..]))
    );
    // an empty value is allowed; the name length may not run past the end
    assert_eq!(
        file::decode_attr_set(&hex("00 01 00 6b")),
        Ok((0, &b"k"[..], &b""[..]))
    );
    assert_eq!(
        file::decode_attr_set(&hex("00 05 00 6b")),
        Err(FrameError::BadLength)
    );
    assert_eq!(
        file::decode_attr_set(&hex("00 05")),
        Err(FrameError::TooShort)
    );
    assert_eq!(file::decode_attr_set(&[]), Err(FrameError::TooShort));
    // MAKE_INDEX: ty 2, name "year"
    let p = file::encode_make_index(2, b"year").unwrap().to_vec();
    assert_eq!(p, hex("02 79 65 61 72"));
    assert_eq!(file::decode_make_index(&p), Ok((2, &b"year"[..])));
    assert_eq!(file::decode_make_index(&[]), Err(FrameError::TooShort));
    // ATTR_LIST's reply
    let (bytes, n) = file::encode_names([&b"a"[..], b"bc", b"def"], 100).unwrap();
    assert_eq!(
        (bytes.to_vec(), n),
        (hex("01 00 61 02 00 62 63 03 00 64 65 66"), 3)
    );
    assert_eq!(dec_names(&bytes), Ok(vec![&b"a"[..], b"bc", b"def"]));
    let (bytes, n) = file::encode_names([&b"a"[..], b"bc", b"def"], 7).unwrap();
    assert_eq!(
        (bytes.to_vec(), n),
        (hex("01 00 61 02 00 62 63"), 2),
        "stops before the limit"
    );
    assert_eq!(dec_names(&hex("03 00 61 62")), Err(FrameError::BadLength));
}

#[test]
fn query_goldens_and_rejections() {
    // Eq on index "year": flags 1; payload: index (len 4) "year", value (len 8) 1999 little-endian
    let q = file::Query {
        index: b"year",
        term: file::QueryTerm::Eq(&1999u64.to_le_bytes()),
        after: None,
        max: 50,
    };
    let (flags, payload) = q.encode().unwrap();
    assert_eq!(flags, 1);
    assert_eq!(
        payload,
        hex("04 00 79 65 61 72 08 00 cf 07 00 00 00 00 00 00")
    );
    assert_eq!(file::decode_query(50, flags, &payload), Ok(q));
    // a range with a lower bound and a position to continue after: flags LO | AFTER = 2 | 8 = 10
    let lo = 5u64.to_le_bytes();
    let key = [0, 0, 0, 0, 0, 0, 7, 0xcf];
    let q = file::Query {
        index: b"year",
        term: file::QueryTerm::Range {
            lo: Some(&lo),
            hi: None,
        },
        after: Some((&key, 5)),
        max: 1000,
    };
    let (flags, payload) = q.encode().unwrap();
    assert_eq!(flags, 10);
    assert_eq!(
        payload,
        hex("04 00 79 65 61 72  08 00 05 00 00 00 00 00 00 00  08 00 00 00 00 00 00 00 07 cf  05 00 00 00 00 00 00 00")
    );
    assert_eq!(file::decode_query(1000, flags, &payload), Ok(q));
    // both bounds, no position: flags LO | HI = 6
    let hi = 9u64.to_le_bytes();
    let q = file::Query {
        index: b"n",
        term: file::QueryTerm::Range {
            lo: Some(&lo),
            hi: Some(&hi),
        },
        after: None,
        max: 3,
    };
    let (flags, payload) = q.encode().unwrap();
    assert_eq!(flags, 6);
    assert_eq!(file::decode_query(3, flags, &payload), Ok(q));
    // an open range: flags 0, only the index
    assert_eq!(
        file::decode_query(7, 0, &hex("01 00 6e")),
        Ok(file::Query {
            index: b"n",
            term: file::QueryTerm::Range { lo: None, hi: None },
            after: None,
            max: 7
        })
    );
    // rejections: an undefined flag, Eq together with a bound, a missing field, bytes left over
    assert_eq!(
        file::decode_query(1, 16, &hex("01 00 6e")),
        Err(FrameError::BadBits)
    );
    assert_eq!(
        file::decode_query(1, 1 | 2, &hex("01 00 6e 00 00")),
        Err(FrameError::BadBits)
    );
    assert_eq!(
        file::decode_query(1, 1, &hex("01 00 6e")),
        Err(FrameError::TooShort)
    );
    assert_eq!(
        file::decode_query(1, 0, &hex("01 00 6e 00")),
        Err(FrameError::BadLength)
    );
    assert_eq!(
        file::decode_query(1, 8, &hex("01 00 6e 01 00 6b 05 00")),
        Err(FrameError::TooShort)
    );
}

#[test]
fn query_hit_goldens() {
    // key 1999 big-endian, node 3, path "d/a"
    let h = file::QueryHit {
        key: &[0, 0, 0, 0, 0, 0, 7, 0xcf],
        id: 3,
        path: b"d/a",
    };
    let (bytes, n, wrote) = file::encode_hits(std::slice::from_ref(&h), None, 100).unwrap();
    assert_eq!((n, wrote), (1, false));
    assert_eq!(
        bytes,
        hex("08 00 00 00 00 00 00 00 07 cf 03 00 00 00 00 00 00 00 03 00 64 2f 61")
    );
    assert_eq!(dec_hits(1, &bytes), Ok((vec![h], None)));
    let two = [h, h];
    let (bytes, n, _) = file::encode_hits(&two, None, 30).unwrap();
    assert_eq!((n, bytes.len()), (1, 23), "the second hit does not fit");
    assert_eq!(dec_hits(1, &hex("08 00 00")), Err(FrameError::BadLength));
    assert_eq!(dec_hits(1, &hex("00 00 01 00")), Err(FrameError::TooShort));
}

/// IOL2: a reply that stops for the server's work budget ends with a resume record `key_len:u16, key, id:u64` (no path), and the reply's
/// `a` says so (`MORE | RESUME`, 3). Normative goldens (T27).
#[test]
fn query_resume_record_goldens() {
    let h = file::QueryHit {
        key: &[0, 0, 0, 0, 0, 0, 7, 0xcf],
        id: 3,
        path: b"d/a",
    };
    let key = [0x61u8, 0x62];
    // one hit, then the cursor: key "ab", node 9
    let (bytes, n, wrote) =
        file::encode_hits(std::slice::from_ref(&h), Some((&key, 9)), 100).unwrap();
    assert_eq!((n, wrote), (1, true));
    assert_eq!(
        bytes,
        hex("08 00 00 00 00 00 00 00 07 cf 03 00 00 00 00 00 00 00 03 00 64 2f 61 02 00 61 62 09 00 00 00 00 00 00 00")
    );
    let resume = Some((&key[..], 9));
    assert_eq!(
        dec_hits(file::query_reply::MORE | file::query_reply::RESUME, &bytes),
        Ok((vec![h], resume))
    );
    // no hit at all: the record alone
    let (bytes, n, wrote) = file::encode_hits(&[], Some((&key, 9)), 100).unwrap();
    assert_eq!((n, wrote), (0, true));
    assert_eq!(bytes, hex("02 00 61 62 09 00 00 00 00 00 00 00"));
    assert_eq!(dec_hits(3, &bytes), Ok((vec![], resume)));
    // without the bit the same bytes are a truncated hit
    assert_eq!(dec_hits(1, &bytes), Err(FrameError::TooShort));
    // the bit and no record
    let (plain, _, _) = file::encode_hits(std::slice::from_ref(&h), None, 100).unwrap();
    assert_eq!(dec_hits(3, &plain), Err(FrameError::BadLength));
    assert_eq!(dec_hits(3, &[]), Err(FrameError::BadLength));
    // a record cut short is refused: in its key, in its id
    assert_eq!(dec_hits(3, &hex("02 00 61")), Err(FrameError::BadLength));
    assert_eq!(
        dec_hits(3, &hex("02 00 61 62 09 00 00")),
        Err(FrameError::TooShort)
    );
    // not every hit fits (room for the record is kept): no record is sent, and the last hit sent is the cursor
    let two = [h, h];
    let (bytes, n, wrote) = file::encode_hits(&two, Some((&key, 9)), 50).unwrap();
    assert_eq!((n, wrote, bytes.len()), (1, false, 23));
    let (bytes, n, wrote) = file::encode_hits(&two, Some((&key, 9)), 35).unwrap();
    assert_eq!(
        (n, wrote, bytes.len()),
        (1, false, 23),
        "the second hit does not fit, so no record follows"
    );
    let (bytes, n, wrote) = file::encode_hits(&two, Some((&key, 9)), 33).unwrap();
    assert_eq!(
        (n, wrote, bytes.len()),
        (0, false, 0),
        "room is kept for the record: the first hit does not fit"
    );
}

#[test]
fn symlink_payload_and_target_rule() {
    let (a, payload) = file::encode_symlink(b"d/l", b"../x").unwrap();
    let payload = payload.to_vec();
    assert_eq!((a, payload.clone()), (3, b"d/l../x".to_vec()));
    assert_eq!(
        file::decode_symlink(a, &payload),
        Ok((&b"d/l"[..], &b"../x"[..]))
    );
    assert_eq!(
        file::decode_symlink(99, &payload),
        Err(FrameError::BadLength)
    );
    // the target rule, with the depth of the link's directory below the connection root
    for (target, depth, ok) in [
        (&b"x"[..], 0, true),
        (b"../x", 0, false),
        (b"../x", 1, true),
        (b"../../x", 1, false),
        (b"a/../../x", 1, true),
        (b"a/../../../x", 1, false),
        (b"./x", 0, true),
        (b"/x", 5, false),
        (b"", 0, false),
        (b"x/", 0, false),
        (b"x//y", 0, false),
        (b"x\0", 0, false),
    ] {
        assert_eq!(
            file::check_link_target(target, depth).is_ok(),
            ok,
            "{:?} at depth {depth}",
            String::from_utf8_lossy(target)
        );
    }
    // IOL1: 4095 bytes (PATH_MAX less the NUL, Linux's symlink limit) is the longest target
    assert!(file::check_link_target(&[b"x/".repeat(2047), b"x".to_vec()].concat(), 0).is_ok());
    assert_eq!(file::MAX_LINK_TARGET, 4095);
    assert!(file::check_link_target(&[b"x/".repeat(2047), b"xx".to_vec()].concat(), 0).is_err());
    assert!(
        file::check_link_target(&vec![b'x'; 256], 0).is_err(),
        "a 256-byte component is too long as a name"
    );
}

#[test]
fn the_new_operations_have_numbers_handle_counts_and_kinds() {
    use file::op;
    for (o, n) in [
        (op::ATTR_SET, 20),
        (op::ATTR_GET, 21),
        (op::ATTR_REMOVE, 22),
        (op::ATTR_LIST, 23),
        (op::MAKE_INDEX, 24),
        (op::QUERY, 25),
        (op::SYMLINK, 26),
        (op::READLINK, 27),
    ] {
        assert_eq!(o, n);
        assert_eq!(op::handles(o), Some(0));
    }
    for o in [op::MAKE_INDEX, op::QUERY, op::SYMLINK, op::READLINK] {
        assert!(op::is_directory_op(o));
    }
    for o in [op::ATTR_SET, op::ATTR_GET, op::ATTR_REMOVE, op::ATTR_LIST] {
        assert!(
            !op::is_directory_op(o),
            "attribute operations act on any connection's node"
        );
    }
    assert_eq!(op::SYNC, 28);
    assert_eq!(op::handles(op::SYNC), Some(0));
    assert!(
        !op::is_directory_op(op::SYNC),
        "sync is valid on either kind of connection"
    );
    assert_eq!(file::status::IO_ERROR, -114);
    assert_eq!(file::status::NO_SPACE, -117);
    // (29 and 30 were DATA_VMO and APPEND, deleted by STR11: the numbers name no operation and are not reused)
    for o in [29, 30] {
        assert_eq!(op::handles(o), None);
        assert!(!op::is_directory_op(o));
    }
    assert_eq!(
        (
            op::LOCK_OWNER,
            op::LOCK,
            op::LOCK_WAIT,
            op::UNLOCK,
            op::TESTLOCK,
            op::LOCK_CANCEL,
            op::LOCK_RIGHTS
        ),
        (31, 32, 33, 34, 35, 36, 37)
    );
    // (MAKE_ROOM, STR10: 38, no handle, valid on a file connection, and its reply carries the two figures)
    assert_eq!(op::MAKE_ROOM, 38);
    assert_eq!(op::handles(op::MAKE_ROOM), Some(0));
    assert!(!op::is_directory_op(op::MAKE_ROOM));
    assert_eq!((file::room::BUDGET, file::room::QUOTA), (1, 2));
    const {
        assert!(
            file::room::BUDGET & !file::flags::ALL == 0
                && file::room::QUOTA & !file::flags::ALL == 0
        )
    };
    let (a, p) = file::room::Answer {
        allowed: 8192,
        written: 3,
    }
    .encode();
    assert_eq!(
        file::room::Answer::decode(a, &p),
        Ok(file::room::Answer {
            allowed: 8192,
            written: 3
        })
    );
    assert!(file::room::Answer::decode(0, &p[..7]).is_err());
    assert_eq!(
        op::handles(39),
        Some(1),
        "MKSOCK carries the owner's handle (SKT6)"
    );
    assert_eq!(op::handles(40), Some(0), "CONNSOCK carries none");
    assert_eq!(op::handles(41), Some(0), "TAG carries none (SGN6)");
    assert_eq!(op::handles(42), None, "42 is not defined");
    assert_eq!(
        [
            file::status::NO_ATTR,
            file::status::NO_INDEX,
            file::status::BAD_VALUE,
            file::status::BAD_TARGET
        ],
        [-110, -111, -112, -113]
    );
}

#[test]
fn the_new_decoders_never_panic_on_any_bytes() {
    let mut r = Rng(0x5eed);
    for _ in 0..20_000 {
        let n = r.below(40) as usize;
        let b: Vec<u8> = (0..n)
            .map(|_| {
                if r.below(3) == 0 {
                    0
                } else {
                    r.below(256) as u8
                }
            })
            .collect();
        let _ = file::decode_attr_set(&b);
        let _ = file::decode_make_index(&b);
        let _ = dec_names(&b);
        let _ = dec_hits(r.below(4), &b);
        let _ = file::decode_symlink(r.below(50), &b);
        let _ = file::decode_query(r.below(10), r.below(32), &b);
        let _ = file::check_link_target(&b, r.below(4) as usize);
    }
}

#[test]
fn queries_and_hits_survive_a_round_trip() {
    let mut r = Rng(77);
    for _ in 0..2_000 {
        let rnd =
            |r: &mut Rng| -> Vec<u8> { (0..r.below(12)).map(|_| r.below(256) as u8).collect() };
        let index = rnd(&mut r);
        let (lo, hi, eq, key) = (rnd(&mut r), rnd(&mut r), rnd(&mut r), rnd(&mut r));
        let term = match r.below(4) {
            0 => file::QueryTerm::Eq(&eq),
            1 => file::QueryTerm::Range {
                lo: Some(&lo),
                hi: None,
            },
            2 => file::QueryTerm::Range {
                lo: None,
                hi: Some(&hi),
            },
            _ => file::QueryTerm::Range {
                lo: Some(&lo),
                hi: Some(&hi),
            },
        };
        let after = (r.below(2) == 0).then_some((key.as_slice(), r.below(1 << 20) * 0x1_0000_0001));
        let q = file::Query {
            index: &index,
            term,
            after,
            max: r.below(2000),
        };
        let (flags, payload) = q.encode().unwrap();
        assert_eq!(file::decode_query(q.max, flags, &payload).as_ref(), Ok(&q));
        let owned: Vec<(Vec<u8>, u64, Vec<u8>)> = (0..r.below(6))
            .map(|_| (rnd(&mut r), r.below(1 << 30) * 0x1_0000_0001, rnd(&mut r)))
            .collect();
        let hits: Vec<file::QueryHit> = owned
            .iter()
            .map(|(k, i, p)| file::QueryHit {
                key: k,
                id: *i,
                path: p,
            })
            .collect();
        let resume = rnd(&mut r);
        let cursor = (r.below(2) == 0).then_some((&resume[..], r.below(1 << 30)));
        let (bytes, n, wrote) = file::encode_hits(&hits, cursor, 4096).unwrap();
        let a = if wrote { file::query_reply::RESUME } else { 0 };
        let (got, back) = dec_hits(a, &bytes).unwrap();
        assert_eq!(got, hits[..n].to_vec());
        assert_eq!(back, wrote.then_some(cursor).flatten());
    }
}

#[test]
fn stat_payload_goldens_and_the_advisory_attribute_helper() {
    use file::{StatInfo, ABSENT};
    let s = StatInfo {
        kind: 1,
        size: 27,
        mtime: 0x0102_0304_0506_0708,
        mode: 0o644,
        uid: 1000,
        gid: ABSENT,
        ino: 0x1122_3344_5566_7788,
        dev: 9,
    };
    let p = s.encode_payload().unwrap().to_vec();
    assert_eq!(
        p,
        hex(
            "01  08 07 06 05 04 03 02 01  a4 01 00 00  e8 03 00 00  ff ff ff ff
             88 77 66 55 44 33 22 11  09 00 00 00 00 00 00 00"
        )
    );
    assert_eq!(StatInfo::decode(27, &p), Ok(s));
    // a socket node's kind byte is 4 (SKT6), and 5 is still no kind
    let mut sock = p.clone();
    sock[0] = 4;
    assert_eq!(
        StatInfo::decode(27, &sock).map(|i| i.kind),
        Ok(file::KIND_SOCKET)
    );
    sock[0] = 5;
    assert!(StatInfo::decode(27, &sock).is_err());
    // a wrong length or an unknown kind is an error, never a misread
    assert!(StatInfo::decode(0, &p[..36]).is_err());
    assert!(StatInfo::decode(
        0,
        &hex("09  00 00 00 00 00 00 00 00  00 00 00 00  00 00 00 00  00 00 00 00  00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00")
    )
    .is_err());
    for n in 0..p.len() {
        assert!(StatInfo::decode(0, &p[..n]).is_err());
    }
    // the attribute helper: little-endian u64, absent when missing, malformed or too big for 32 bits
    assert_eq!(file::attr_u32(Some(&0o755u64.to_le_bytes())), 0o755);
    assert_eq!(file::attr_u32(None), ABSENT);
    assert_eq!(file::attr_u32(Some(&[1, 2, 3])), ABSENT);
    assert_eq!(file::attr_u32(Some(&(1u64 << 40).to_le_bytes())), ABSENT);
    assert_eq!(
        file::attr_u32(Some(&(u32::MAX as u64).to_le_bytes())),
        ABSENT,
        "the sentinel itself is not a value"
    );
    assert_eq!(file::ATTR_POSIX_MODE, b"posix.mode");
}

#[test]
fn terminal_provider_requests_round_trip_and_reject_junk() {
    use proto::console::term::{decode, OP_ATTACH, OP_DETACH, OP_HANGUP};
    let encode = |t: u32, o: u16| proto::console::term::encode(t, o).unwrap().to_vec();
    for (op, handles) in [(OP_ATTACH, 1), (OP_DETACH, 0), (OP_HANGUP, 0)] {
        assert_eq!(decode(&encode(7, op), handles), Some((7, op)));
        // the wrong number of handles is refused: an attach without a socket, a hangup that smuggles one in
        assert_eq!(decode(&encode(7, op), 1 - handles), None);
        assert_eq!(decode(&encode(7, op), 2), None);
    }
    assert_eq!(decode(&encode(7, 9), 0), None);
    assert_eq!(decode(&[0; 7], 0), None);
    let mut junk = encode(7, OP_DETACH);
    junk[6] = 1;
    assert_eq!(decode(&junk, 0), None);
}

// --- devmgr: the PCI operations (IOMMU8; the bytes worked out by hand from the layout in proto/src/devmgr.rs) ---

#[test]
fn devmgr_list_pci_golden_bytes_and_errors() {
    use proto::devmgr::*;
    assert_eq!(
        encode_list_pci(7).unwrap().to_vec(),
        hex("07 00 00 00 06 00 00 00")
    );
    assert_eq!(decode_list_pci(&hex("07 00 00 00 06 00 00 00")), Ok(7));
    assert_eq!(
        decode_list_pci(&hex("07 00 00 00 06 00 01 00")),
        Err(Some(7)),
        "nonzero index"
    );
    assert_eq!(
        decode_list_pci(&encode_claim_pci(7, 0).unwrap()),
        Err(Some(7))
    );
    let e = [
        PciEntry {
            rid: 0x20,
            vendor: 0x1af4,
            device: 0x1044,
            flags: PCI_CLAIMABLE | PCI_MSIX | PCI_VIRTIO | PCI_ACCESS_PLATFORM,
            class: 0x00ff00,
        },
        PciEntry {
            rid: 0x28,
            vendor: 0x1af4,
            device: 0x1042,
            flags: PCI_MSIX | PCI_VIRTIO | PCI_CLAIMED,
            class: 0x010000,
        },
    ];
    let r = encode_list_pci_reply(9, &e).unwrap().to_vec();
    assert_eq!(
        r,
        hex("09 00 00 00 00 00 00 00 02 00 00 00 \
             20 00 f4 1a 44 10 0f 00 00 ff 00 00 \
             28 00 f4 1a 42 10 26 00 00 00 01 00")
    );
    assert_eq!(dec_list(&r), Some((9, Status::Ok, e.to_vec())));
    assert_eq!(dec_list(&r[..r.len() - 1]), None, "short");
    let mut lying = r.clone();
    lying[8] = 3; // a count the message does not hold
    assert_eq!(dec_list(&lying), None);
    lying[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(dec_list(&lying), None);
    assert_eq!(
        dec_list(&encode_reply(9, Status::Failed).unwrap()),
        Some((9, Status::Failed, vec![]))
    );
    assert_eq!(
        dec_list(&encode_reply(9, Status::Ok).unwrap()),
        None,
        "an Ok is always the long form"
    );
    let mut not_ok = r.clone();
    not_ok[4] = 5;
    assert_eq!(dec_list(&not_ok), None, "a long reply that is not Ok");
    assert!(encode_list_pci_reply(1, &vec![e[0]; MAX_PCI_ENTRIES + 1]).is_err());
    assert_eq!(Status::from_i32(6), Some(Status::Refused));
}

#[test]
fn devmgr_net_and_rng_claims_golden_bytes() {
    use proto::devmgr::*;
    // ClaimNet, ClaimRng and ReclaimNet (IOMMU11): the request layout of OpenBlock with their own op; the reply is ClaimPci's
    assert_eq!(
        encode_claim_net(7, 0).unwrap().to_vec(),
        hex("07 00 00 00 03 00 00 00")
    );
    assert_eq!(
        encode_claim_rng(7, 0).unwrap().to_vec(),
        hex("07 00 00 00 04 00 00 00")
    );
    assert_eq!(
        encode_reclaim_net(7, 0).unwrap().to_vec(),
        hex("07 00 00 00 08 00 00 00")
    );
    assert_eq!(
        decode_reclaim_net(&hex("07 00 00 00 08 00 01 00")),
        Ok((7, 1))
    );
    assert_eq!(
        decode_reclaim_net(&encode_claim_pci(7, 1).unwrap()),
        Err(Some(7))
    );
    assert_eq!(
        decode_claim_pci(&encode_reclaim_net(7, 1).unwrap()),
        Err(Some(7))
    );
    assert_eq!(
        op_of(&encode_reclaim_net(7, 1).unwrap()),
        Some(OP_RECLAIM_NET)
    );
    assert_eq!((NET_DMA_QUEUE, NET_DMA_RX, NET_DMA_TX), (0, 1, 2));
}

#[test]
fn devmgr_claim_pci_golden_bytes_and_errors() {
    use proto::devmgr::*;
    assert_eq!(
        encode_claim_pci(7, 0x28).unwrap().to_vec(),
        hex("07 00 00 00 07 00 28 00")
    );
    assert_eq!(
        decode_claim_pci(&hex("07 00 00 00 07 00 28 00")),
        Ok((7, 0x28))
    );
    assert_eq!(decode_claim_pci(&hex("07 00 00 00 07 00 28")), Err(Some(7)));
    assert_eq!(
        decode_claim_pci(&encode_claim_net(7, 0x28).unwrap()),
        Err(Some(7))
    );
    assert_eq!(
        decode_request(&encode_claim_pci(7, 0).unwrap()),
        Err(Some(7)),
        "OpenBlock refuses it"
    );
    let c = PciClaim {
        vendor: 0x1af4,
        device: 0x1042,
        bar_bytes: 0x4000,
        common: (0, 0x1000),
        notify: (0x3000, 0x1000),
        notify_multiplier: 4,
        isr: (0x1000, 0x1000),
        device_cfg: (0x2000, 0x1000),
        dma_pages: FVec::try_collect(vec![1, 4]).unwrap(),
        irqs: FVec::try_collect(vec![
            PciIrq {
                entry: 0,
                what: IRQ_CONFIG,
            },
            PciIrq { entry: 1, what: 0 },
        ])
        .unwrap(),
    };
    let r = encode_claim_pci_reply(9, &c).unwrap().to_vec();
    assert_eq!(
        r,
        hex("09 00 00 00 00 00 00 00 f4 1a 42 10 \
             00 40 00 00 00 00 00 00 \
             00 00 00 00 00 10 00 00 \
             00 30 00 00 00 10 00 00 \
             04 00 00 00 \
             00 10 00 00 00 10 00 00 \
             00 20 00 00 00 10 00 00 \
             02 00 00 00 01 00 00 00 04 00 00 00 \
             02 00 00 00 00 00 ff ff 01 00 00 00")
    );
    assert_eq!(
        c.handles(),
        6,
        "the BAR, the domain, two DMA VMOs, two interrupts"
    );
    assert_eq!(
        (c.irq(IRQ_CONFIG), c.irq(0), c.irq(1)),
        (Some((4, 0)), Some((5, 1)), None),
        "the handle index and entry of each interrupt"
    );
    assert_eq!(
        (irq_entry(IRQ_CONFIG), irq_entry(0), irq_entry(2)),
        (0, 1, 3)
    );
    assert_eq!(
        dec_claim(&r),
        Some((9, Status::Ok, Some(c.try_clone().unwrap())))
    );
    assert_eq!(dec_claim(&r[..r.len() - 4]), None, "an interrupt missing");
    let mut lying = r.clone();
    lying[68] = 17;
    assert_eq!(dec_claim(&lying), None, "more interrupts than the limit");
    let mut lying = r.clone();
    lying[68] = 1;
    assert_eq!(
        dec_claim(&lying),
        None,
        "an interrupt count that disagrees with the length"
    );
    let mut lying = r.clone();
    lying[72] = 5;
    assert_eq!(
        dec_claim(&lying),
        None,
        "an interrupt at an entry its meaning does not have"
    );
    let mut lying = r.clone();
    lying[76..80].copy_from_slice(&[0, 0, 0xff, 0xff]);
    assert_eq!(
        dec_claim(&lying),
        None,
        "two interrupts with the same meaning"
    );
    for bad in [
        vec![PciIrq { entry: 0, what: 0 }],
        vec![PciIrq { entry: 1, what: 0 }, PciIrq { entry: 1, what: 0 }],
    ] {
        let bad = PciClaim {
            irqs: FVec::try_collect(bad).unwrap(),
            ..c.try_clone().unwrap()
        };
        assert!(encode_claim_pci_reply(9, &bad).is_err(), "{:?}", bad.irqs);
    }
    let mut lying = r.clone();
    lying[56] = 9;
    assert_eq!(dec_claim(&lying), None, "more DMA VMOs than the limit");
    let mut lying = r.clone();
    lying[4] = 3;
    assert_eq!(dec_claim(&lying), None, "a long reply that is not Ok");
    assert_eq!(
        dec_claim(&encode_reply(9, Status::Refused).unwrap()),
        Some((9, Status::Refused, None))
    );
    // the second message, once bus mastering is on: the plain Ok, which is never a claim reply
    let started = encode_reply(9, Status::Ok).unwrap().to_vec();
    assert_eq!(started, [9, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(dec_claim(&started), None);
    assert_eq!(decode_claim_pci_started(&started), Some(9));
    assert_eq!(
        decode_claim_pci_started(&encode_reply(9, Status::Refused).unwrap()),
        None
    );
    assert_eq!(
        decode_claim_pci_started(&encode_claim_pci_reply(9, &c).unwrap()),
        None
    );
    // IOL4: the bound is the handles one message carries (the BAR, the domain, the DMA VMOs, the interrupts), by name
    let most = abi::limits::MAX_MSG_HANDLES;
    let claim_of = |dma: usize, irqs: usize| PciClaim {
        dma_pages: FVec::try_collect(vec![1; dma]).unwrap(),
        irqs: FVec::try_collect((0..irqs as u16).map(|q| PciIrq {
            entry: q + 1,
            what: q,
        }))
        .unwrap(),
        ..c.try_clone().unwrap()
    };
    // 2 + 20 + (MAX_MSG_HANDLES - 22) handles encode and decode, one more is refused
    let full = claim_of(20, most - 22);
    assert_eq!(full.handles(), most);
    let enc = encode_claim_pci_reply(9, &full).unwrap().to_vec();
    assert!(enc.len() <= MAX_CLAIM_REPLY);
    let (_, st, back) = dec_claim(&enc).unwrap();
    assert_eq!((st, back), (Status::Ok, Some(full)));
    assert!(encode_claim_pci_reply(9, &claim_of(20, most - 21)).is_err());
    assert!(encode_claim_pci_reply(9, &claim_of(21, most - 22)).is_err());
    // a reply whose counts name more handles than one message carries is refused, without sizing anything from the counts
    let mut over = encode_claim_pci_reply(9, &claim_of(20, most - 22))
        .unwrap()
        .to_vec();
    let at_irqs = PCI_CLAIM_FIXED_LEN + 4 * 20;
    over[at_irqs..at_irqs + 4].copy_from_slice(&(most as u32 - 21).to_le_bytes());
    over.extend_from_slice(&[0u8; 4]);
    assert_eq!(dec_claim(&over), None);
    let mut huge = enc.clone();
    huge[56..60].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(dec_claim(&huge), None);
    // random bytes never panic
    let mut r = Rng(0x5eed);
    for _ in 0..20000 {
        let n = r.below(120) as usize;
        let b: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
        let _ = dec_claim(&b);
        let _ = decode_claim_pci_started(&b);
        let _ = dec_list(&b);
        let _ = decode_claim_pci(&b);
        let _ = decode_list_pci(&b);
    }
}

/// IOMMU10: a block driver's startup carries its claim as an argument (hexadecimal: an argument holds no NUL), and its roles name the
/// BAR, the domain handle, the two DMA VMOs and the two interrupts; the old wired-interrupt role (13) is gone.
#[test]
fn a_drivers_claim_travels_as_its_startup_argument() {
    use proto::devmgr::*;
    let c = PciClaim {
        vendor: 0x1af4,
        device: 0x1042,
        bar_bytes: 0x4000,
        common: (0, 0x1000),
        notify: (0x3000, 0x1000),
        notify_multiplier: 4,
        isr: (0x1000, 0x1000),
        device_cfg: (0x2000, 0x1000),
        dma_pages: FVec::try_collect(vec![1, 4]).unwrap(),
        irqs: FVec::try_collect(vec![
            PciIrq {
                entry: 0,
                what: IRQ_CONFIG,
            },
            PciIrq { entry: 1, what: 0 },
        ])
        .unwrap(),
    };
    let a = encode_claim_arg(&c).unwrap().to_vec();
    // worked out by hand: the reply's bytes with txid 0, two digits each, lower case
    assert_eq!(
        &a[..24],
        b"0000000000000000f41a4210",
        "txid 0, Ok, vendor and device"
    );
    assert_eq!(a.len(), 2 * (PCI_CLAIM_FIXED_LEN + 4 * 2 + 4 + 4 * 2));
    assert!(!a.contains(&0));
    assert_eq!(dec_claim_arg(&a), Some(c.try_clone().unwrap()));
    let s = Startup {
        args: fvv(vec![b"blkd".to_vec(), a.clone()]),
        roles: fvr(vec![
            (Role::BlkMmio, 0),
            (Role::DeviceDomain, 1),
            (Role::BlkQueueDma, 2),
            (Role::BlkDma, 3),
            (Role::DeviceIrqConfig, 4),
            (Role::DeviceIrqQueue(0), 5),
            (Role::ServiceBlk, 6),
        ]),
        ..Startup::default()
    };
    assert_eq!(Startup::decode(s.encode().unwrap().bytes(), 7).unwrap(), s);
    assert_eq!(
        (Role::DeviceDomain.to_u32(), Role::BlkQueueDma.to_u32()),
        (53, 54)
    );
    assert_eq!(Role::from_u32(53), Some(Role::DeviceDomain));
    assert_eq!(Role::from_u32(54), Some(Role::BlkQueueDma));
    assert_eq!(Role::from_u32(55), Some(Role::FsRoot));
    assert_eq!(Role::from_u32(56), Some(Role::ServiceMemd));
    assert_eq!(Role::from_u32(57), Some(Role::MemdControl));
    assert_eq!(Role::from_u32(58), Some(Role::MemdAttach));
    assert_eq!(Role::from_u32(59), Some(Role::OwnJob));
    assert_eq!(Role::from_u32(60), Some(Role::ServiceLaunchSecond));
    assert_eq!(Role::ServiceLaunchSecond.to_u32(), 60);
    // DSC2: the descriptor bundle (61 to 63, the standard streams' streams of STR9, are retired)
    assert_eq!(Role::from_u32(64), Some(Role::Descriptors));
    assert_eq!(Role::Descriptors.to_u32(), 64);
    // SGN6: a process's connection to the process server, and a connection that is no process's
    assert_eq!(Role::from_u32(65), Some(Role::Process));
    assert_eq!(Role::from_u32(66), Some(Role::ServicePid));
    assert_eq!(
        (Role::Process.to_u32(), Role::ServicePid.to_u32()),
        (65, 66)
    );
    // SGN5: the read-only clock page and the step event
    assert_eq!(Role::from_u32(67), Some(Role::Clock));
    assert_eq!(Role::from_u32(68), Some(Role::ClockStep));
    assert_eq!((Role::Clock.to_u32(), Role::ClockStep.to_u32()), (67, 68));
    // SGN9: the `Process` connection of a program an `exec` started
    assert_eq!(Role::from_u32(69), Some(Role::ProcessExec));
    assert_eq!(Role::ProcessExec.to_u32(), 69);
    for retired in [61, 62, 63, 70] {
        assert_eq!(Role::from_u32(retired), None);
    }
    assert_eq!(
        Role::from_u32(13),
        None,
        "the wired interrupt's role is retired"
    );
    assert_eq!(
        Role::from_u32(23),
        None,
        "the network device's wired interrupt's role is retired (IOMMU11)"
    );
    // anything else is refused: an odd length, upper case, a digit that is no digit, a reply with another txid or an error
    let mut odd = a.clone();
    odd.pop();
    assert_eq!(dec_claim_arg(&odd), None);
    assert_eq!(dec_claim_arg(&a.to_ascii_uppercase()), None);
    let mut junk = a.clone();
    junk[30] = b'g';
    assert_eq!(dec_claim_arg(&junk), None);
    let mut other = a.clone();
    other[1] = b'1';
    assert_eq!(dec_claim_arg(&other), None, "txid 1");
    assert_eq!(dec_claim_arg(b"0000000003000000"), None, "an error reply");
    assert_eq!(dec_claim_arg(b""), None);
}

/// OD197: the `c` of an Account request is its payload: empty, or eight little-endian bytes; nothing else.
#[test]
fn account_file_bytes_payload_is_empty_or_eight_bytes() {
    use proto::file::account_file_bytes as c;
    assert_eq!(c(&[]), Some(0));
    assert_eq!(c(&4096u64.to_le_bytes()), Some(4096));
    assert_eq!(c(&[1; 7]), None);
    assert_eq!(c(&[1; 9]), None);
}

#[test]
fn a_spawn_head_that_claims_more_than_arg_max_is_refused_before_any_read() {
    // (the strings are in a VMO the shell has not read yet: a head of 1,048,576 empty strings would make it read 4 MiB and allocate 16 MiB)
    let mut head = Vec::new();
    head.extend_from_slice(&7u32.to_le_bytes());
    head.extend_from_slice(&1u16.to_le_bytes()); // OP_SPAWN
    head.extend_from_slice(&0u16.to_le_bytes());
    head.extend_from_slice(&1_048_576u32.to_le_bytes()); // nargs
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(&4_194_304u32.to_le_bytes()); // strings_len
    head.extend_from_slice(&1u32.to_le_bytes()); // FLAG_STRINGS_VMO
    head.extend_from_slice(&1u32.to_le_bytes());
    head.push(b'p');
    assert!(proto::spawn::decode_head(&head).is_err());
}

// --- LLIM3 review: the head rewrites (HD4), the shell's refusals, the strings block a sender chooses ---

fn big_startup(nargs: usize, roles: usize) -> Startup {
    Startup {
        args: fvv((0..nargs)
            .map(|i| format!("argument-{i:06}").into_bytes())
            .collect()),
        env: fvv(vec![b"A=1".to_vec()]),
        namespace: fvn(vec![(b"/n".to_vec(), 0)]),
        roles: fvr((0..roles)
            .map(|i| (Role::from_u32(1 + i as u32).unwrap(), 1 + i as u32))
            .collect()),
    }
}

#[test]
fn a_split_head_is_rewritten_with_a_role_added_and_decodes_to_the_same_startup_plus_it() {
    let s = big_startup(5000, 2); // 5000 strings of 15 bytes + 4: over 32 KiB
    let Encoded::Split { head, strings } = s.encode_with_handles(3).unwrap() else {
        panic!("over the inline limit");
    };
    let mut h = Startup::decode_head(&head, 4).unwrap();
    assert!(h.strings_handle.is_some());
    assert!(
        h.encode_inline(&strings).unwrap().is_none(),
        "a split head is not re-encoded inline"
    );
    h.roles.try_push((Role::Debug, 4)).unwrap();
    let nh = h.encode_split().unwrap().unwrap();
    let again = Startup::decode_head(&nh, 5).unwrap();
    assert_eq!(again.strings_handle, h.strings_handle);
    let full = again.with_strings(&strings).unwrap();
    let mut want = s.try_clone().unwrap();
    want.roles.try_push((Role::Debug, 4)).unwrap();
    assert_eq!(full, want);
    // a role that names the strings' handle is the duplicate the decoder refuses
    let mut dup = h.try_clone().unwrap();
    let sh = dup.strings_handle.unwrap();
    dup.roles.try_push((Role::Tty, sh)).unwrap();
    let b = dup.encode_split().unwrap().unwrap();
    assert_eq!(
        Startup::decode_head(&b, 5),
        Err(StartupError::DuplicateHandle)
    );
}

#[test]
fn an_inline_head_is_rewritten_with_a_role_added_and_refuses_what_does_not_fit() {
    let s = big_startup(10, 2);
    let inline = s.encode().unwrap().inline().unwrap();
    let mut h = Startup::decode_head(&inline, 3).unwrap();
    assert!(h.strings_handle.is_none());
    assert!(
        h.encode_split().unwrap().is_none(),
        "an inline head has no strings handle"
    );
    let strings = inline[h.head_len..].to_vec();
    assert!(
        h.encode_inline(&strings[1..]).unwrap().is_none(),
        "the strings are not this head's"
    );
    h.roles.try_push((Role::Debug, 3)).unwrap();
    let nb = h.encode_inline(&strings).unwrap().unwrap();
    let mut want = s.try_clone().unwrap();
    want.roles.try_push((Role::Debug, 3)).unwrap();
    assert_eq!(Startup::decode(&nb, 4).unwrap(), want);
    // the boundary: 252 named handles still fit, 253 do not
    let mut many = h.try_clone().unwrap();
    many.roles = fvr((0..proto::startup::MAX_HANDLES - 1)
        .map(|i| (Role::Debug, i as u32 + 1))
        .collect());
    assert!(many.encode_inline(&strings).unwrap().is_some());
    many.roles.try_push((Role::Debug, 999)).unwrap();
    assert!(many.encode_inline(&strings).unwrap().is_none());
    // a split head: 251 names and the strings' handle are 252, 252 and it are 253
    let Encoded::Split { head, .. } = big_startup(5000, 0).encode_with_handles(1).unwrap() else {
        panic!("split");
    };
    let mut sh = Startup::decode_head(&head, 2).unwrap();
    sh.namespace.clear();
    sh.roles = fvr((0..proto::startup::MAX_HANDLES - 1)
        .map(|i| (Role::Debug, i as u32 + 1))
        .collect());
    sh.strings_handle = Some(0);
    assert!(sh.encode_split().unwrap().is_some());
    sh.roles.try_push((Role::Debug, 999)).unwrap();
    assert!(sh.encode_split().unwrap().is_none());
}

#[test]
fn the_shells_refusals_say_e2big_for_a_request_over_the_bounds_and_keep_the_channel() {
    use proto::spawn::SpawnError as E;
    assert_eq!(E::TooBig.refusal(), (file::status::ARG_TOO_BIG, true));
    for e in [
        E::TooShort,
        E::BadOp,
        E::TooMany,
        E::BadLength,
        E::BlockMissing,
    ] {
        assert_eq!(e.refusal(), (file::status::BAD_REQUEST, false), "{e:?}");
    }
    // and the decoder gives TooBig for each way over: a string of 131,072, a total over 2 MiB, a head that claims more than the rule allows
    let long = vec![b'x'; proto::startup::ARG_STRLEN_MAX];
    assert_eq!(
        proto::spawn::encode(1, b"p", &[&long], &[]).unwrap_err(),
        E::TooBig
    );
    let part = vec![b'x'; 100_000];
    let many: Vec<&[u8]> = (0..22).map(|_| &part[..]).collect();
    assert_eq!(
        proto::spawn::encode(1, b"p", &many, &[]).unwrap_err(),
        E::TooBig
    );
    // a program's name that cannot share a message with the head of a request whose strings are in a VMO
    let name = vec![b'n'; 131_071];
    let args: Vec<Vec<u8>> = (0..5000)
        .map(|i| format!("argument-{i:06}").into_bytes())
        .collect();
    let a: Vec<&[u8]> = args.iter().map(|v| &v[..]).collect();
    assert_eq!(
        proto::spawn::encode(1, &name, &a, &[]).unwrap_err(),
        E::TooBig
    );
}

/// The strings a sender puts in a VMO are its choice, whole: with a valid head, any bytes there give a startup or an error and never a panic, and what
/// is accepted is what the encoder would make again.
#[test]
fn a_hostile_strings_block_is_accepted_whole_or_refused_and_never_panics() {
    let mut rng = Rng(0x5eed_1155);
    let s = big_startup(3000, 1);
    let Encoded::Split { head, strings } = s.encode_with_handles(2).unwrap() else {
        panic!("split");
    };
    let h = Startup::decode_head(&head, 3).unwrap();
    for case in 0..3000u32 {
        let mut b = strings.to_vec();
        match case % 4 {
            0 => {
                for _ in 0..1 + rng.below(8) {
                    let i = rng.below(b.len() as u64) as usize;
                    b[i] = rng.next() as u8;
                }
            }
            1 => {
                // a length word that claims the rest, or more
                let i = (rng.below(3000) * 19) as usize % (b.len() - 4);
                b[i..i + 4].copy_from_slice(&(rng.next() as u32).to_le_bytes());
            }
            2 => b.truncate(rng.below(b.len() as u64) as usize),
            _ => b.iter_mut().for_each(|x| *x = rng.next() as u8),
        }
        if let Ok(got) = h.with_strings(&b) {
            // accepted: it is the block's own strings, and encodes to this block again
            if let Encoded::Split { strings: s2, .. } = got.encode_with_handles(2).unwrap() {
                assert_eq!(s2, b, "case {case}");
            }
        }
    }
    // the same for a spawn request's block
    let args: Vec<Vec<u8>> = (0..3000)
        .map(|i| format!("argument-{i:06}").into_bytes())
        .collect();
    let a: Vec<&[u8]> = args.iter().map(|v| &v[..]).collect();
    let proto::spawn::Encoded::Split { head, strings } =
        proto::spawn::encode(7, b"prog", &a, &[]).unwrap()
    else {
        panic!("split");
    };
    let sh = proto::spawn::decode_head(&head).unwrap();
    for case in 0..3000u32 {
        let mut b = strings.to_vec();
        match case % 3 {
            0 => {
                let i = rng.below(b.len() as u64) as usize;
                b[i] = rng.next() as u8;
            }
            1 => {
                let i = (rng.below(3000) * 19) as usize % (b.len() - 4);
                b[i..i + 4].copy_from_slice(&(rng.next() as u32).to_le_bytes());
            }
            _ => b.iter_mut().for_each(|x| *x = rng.next() as u8),
        }
        let _ = sh.with_strings(&b);
    }
}

#[test]
fn a_lock_conflict_packs_and_unpacks() {
    use file::lock::{Conflict, CONFLICT_PAYLOAD, EXCLUSIVE, SHARED};
    let c = Conflict {
        start: 0x0102,
        end: file::lock::END,
        kind: EXCLUSIVE,
        pid: 0x0a0b_0c0d,
    };
    let p = c.to_bytes();
    assert_eq!(
        p.to_vec(),
        hex("ff ff ff ff ff ff ff ff  02  0d 0c 0b 0a 00 00 00 00")
    );
    assert_eq!(Conflict::decode(0x0102, &p), Ok(Some(c)));
    assert_eq!(
        Conflict::decode(0, &[]),
        Ok(None),
        "no conflict is an empty payload"
    );
    // a payload of another length, or a kind that is neither, is an error and never a misread
    for n in 1..CONFLICT_PAYLOAD {
        assert!(Conflict::decode(0, &p[..n]).is_err());
    }
    let mut bad = p;
    bad[8] = 0;
    assert!(Conflict::decode(0, &bad).is_err());
    bad[8] = 3;
    assert!(Conflict::decode(0, &bad).is_err());
    bad[8] = SHARED;
    assert!(Conflict::decode(0, &bad).is_ok());
    // the statuses are the ones FILE-STATUS lists
    assert_eq!(
        [
            file::status::DEADLOCK,
            file::status::LOCK_BUSY,
            file::status::LOCK_LIMIT
        ],
        [-120, -121, -122]
    );
}
