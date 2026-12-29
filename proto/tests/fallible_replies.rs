//! QDEF0 / D20 / FA4: a server that cannot grow refuses with NO_MEMORY and keeps running. Every encoder of a protocol writes into a buffer it reserved
//! in one step (`encode_x_into(&mut FVec<u8>, ..) -> Result<(), NoMemory>`): under the N-th-allocation-failure sweep (`failalloc`) each one either
//! succeeds with the same bytes as the plain form or answers `NoMemory` and leaves the buffer as it was. A reply that does not fit becomes the header alone
//! with the protocol's no-memory status, and when not even that fits there is no reply (`None`: the server ends the connection, it does not abort).

use failalloc::{sweep_eq, SweepStats};
use falloc::{FVec, NoMemory};
use proto::{blk, bootimg, clock, console, devmgr, file, launch, memd, random, spawn, startup};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// A buffer that already holds something: an encoder appends to it (or, for the request encoders that clear first, replaces it).
fn seeded() -> FVec<u8> {
    FVec::try_from_slice(&[0xaa, 0xbb, 0xcc]).unwrap()
}

/// Sweep an `_into` encoder: every refusal leaves the buffer as it was, and the success writes the same bytes the plain form does.
fn sweep_into(
    want: &[u8],
    mut op: impl FnMut(&mut FVec<u8>) -> Result<(), NoMemory>,
) -> SweepStats {
    let mut ok = seeded();
    op(&mut ok).unwrap();
    assert_eq!(&ok[3..], want, "the appended bytes are the plain form's");
    let s = sweep_eq(seeded, &mut op, |b: &FVec<u8>| b.to_vec());
    assert!(
        s.points > 0 && s.refusals > 0,
        "an encoder allocates, and a refusal is an answer: {s:?}"
    );
    s
}

#[test]
fn one_encoder_of_every_protocol_is_all_or_nothing() {
    // blk
    let body = vec![7u8; 4096];
    sweep_into(
        &blk::encode_reply(5, blk::Status::Ok, &body).unwrap(),
        |b| blk::encode_reply_into(b, 5, blk::Status::Ok, &body),
    );
    // random
    sweep_into(&random::encode_reply(3, 0, &body).unwrap(), |b| {
        random::encode_reply_into(b, 3, 0, &body)
    });
    sweep_into(&random::encode_read(3, 9).unwrap(), |b| {
        random::encode_read_into(b, 3, 9)
    });
    // memd
    sweep_into(&memd::encode_reply(9, 0, &body).unwrap(), |b| {
        memd::encode_reply_into(b, 9, 0, &body)
    });
    // clock, launch, console
    sweep_into(&clock::encode_now(1).unwrap(), |b| {
        clock::encode_now_into(b, 1)
    });
    sweep_into(&launch::encode_reply(1, 0).unwrap(), |b| {
        launch::encode_reply_into(b, 1, 0)
    });
    sweep_into(
        &console::encode(1, console::Control::SetSize { cols: 80, rows: 24 }).unwrap(),
        |b| console::encode_into(b, 1, console::Control::SetSize { cols: 80, rows: 24 }),
    );
    // devmgr
    sweep_into(&devmgr::encode_claim_pci(1, 0x20).unwrap(), |b| {
        devmgr::encode_claim_pci_into(b, 1, 0x20)
    });
    let entries = [devmgr::PciEntry {
        rid: 1,
        vendor: 2,
        device: 3,
        flags: 4,
        class: 5,
    }; 3];
    sweep_into(&devmgr::encode_list_pci_reply(1, &entries).unwrap(), |b| {
        devmgr::encode_list_pci_reply_into(b, 1, &entries).map_err(|_| NoMemory)
    });
    // spawn
    sweep_into(&spawn::encode_signal(1, 2, 3).unwrap(), |b| {
        spawn::encode_signal_into(b, 1, 2, 3)
    });
    // file
    let reply = file::Reply {
        txid: 1,
        status: 0,
        a: 2,
        payload: &body[..100],
    };
    sweep_into(&reply.encode().unwrap(), |b| {
        reply.encode_into(b).map_err(|_| NoMemory)
    });
    let q = file::Query {
        index: b"year",
        term: file::QueryTerm::Eq(b"1999"),
        after: Some((b"k", 9)),
        max: 5,
    };
    sweep_into(&q.encode().unwrap().1, |b| q.encode_into(b).map(|_| ()));
}

#[test]
fn a_listing_entry_by_entry_and_in_one_go_fails_cleanly() {
    let names: Vec<String> = (0..50).map(|i| format!("name{i}")).collect();
    let es: Vec<file::DirEntry<'_>> = names
        .iter()
        .map(|n| file::DirEntry {
            id: 0,
            is_dir: false,
            is_link: false,
            is_socket: false,
            name: n.as_bytes(),
        })
        .collect();
    let (want, n) = file::encode_entries(&es, 200).unwrap();
    let want = want.to_vec();
    assert!(n > 10 && n < 50);
    let s = sweep_eq(
        seeded,
        |b| file::encode_entries_into(b, &es, 200).map(|m| assert_eq!(m, n)),
        |b: &FVec<u8>| b.to_vec(),
    );
    assert!(s.refusals > 0, "{s:?}");
    // one entry at a time (a server's page): a refusal leaves the page as it was
    let s = sweep_eq(
        FVec::<u8>::new,
        |out| {
            for e in &es[..12] {
                file::push_entry(out, 4096, e.is_dir, e.is_link, e.id, e.name)?;
            }
            Ok::<(), NoMemory>(())
        },
        |b: &FVec<u8>| b.to_vec(),
    );
    assert!(s.refusals > 0, "{s:?}");
    let _ = want;
}

#[test]
fn a_reply_that_does_not_fit_is_a_short_no_memory_and_when_nothing_fits_there_is_none() {
    let body = vec![7u8; 4096];
    // (the first allocation fails: the full reply is refused, the header alone is made)
    failalloc::start(1);
    failalloc::arm();
    let short = blk::try_encode_reply(5, blk::Status::Ok, &body);
    failalloc::disarm();
    let short = short.unwrap();
    assert_eq!(short.len(), blk::REPLY_HEADER);
    assert_eq!(short[..4], 5u32.to_le_bytes());
    assert_eq!(
        i32::from_le_bytes(short[4..8].try_into().unwrap()),
        blk::Status::NoMemory as i32
    );
    assert_eq!(blk::Status::from_i32(7), Some(blk::Status::NoMemory));
    // (every allocation fails: no reply at all)
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    assert!(blk::try_encode_reply(5, blk::Status::Ok, &body).is_none());
    assert!(random::try_encode_reply(3, random::status::OK, &body).is_none());
    assert!(memd::try_encode_reply(9, memd::status::OK, &body).is_none());
    failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(1);
    failalloc::arm();
    let short = random::try_encode_reply(3, random::status::OK, &body).unwrap();
    failalloc::disarm();
    assert_eq!(
        random::decode_reply(&short),
        Some((3, random::status::NO_MEMORY, &[][..]))
    );
    failalloc::start(1);
    failalloc::arm();
    let short = memd::try_encode_reply(9, memd::status::OK, &body).unwrap();
    failalloc::disarm();
    let r = memd::decode_reply(&short).unwrap();
    assert_eq!(
        (r.txid, r.status, r.payload.len()),
        (9, memd::status::NO_ROOM, 0)
    );
    failalloc::start(0);
    // and with room, the full reply
    let full = blk::try_encode_reply(5, blk::Status::Ok, &body).unwrap();
    assert_eq!(full, blk::encode_reply(5, blk::Status::Ok, &body).unwrap());
}

#[test]
fn the_array_replies_are_the_vector_replies() {
    assert_eq!(
        proto::clock::reply_bytes(3, 0, 99, 2).to_vec(),
        proto::clock::encode_reply(3, 0, 99, 2).unwrap().to_vec()
    );
    assert_eq!(
        proto::devmgr::reply_bytes(4, proto::devmgr::Status::NoMemory).to_vec(),
        proto::devmgr::encode_reply(4, proto::devmgr::Status::NoMemory)
            .unwrap()
            .to_vec()
    );
    assert_eq!(
        proto::launch::reply_bytes(5, -3).to_vec(),
        proto::launch::encode_reply(5, -3).unwrap().to_vec()
    );
    assert_eq!(
        proto::console::reply_bytes(6, 1).to_vec(),
        proto::console::encode_reply(6, 1).unwrap().to_vec()
    );
    assert_eq!(
        proto::console::reply_value_bytes(7, 0, 9).to_vec(),
        proto::console::encode_reply_value(7, 0, 9)
            .unwrap()
            .to_vec()
    );
    let info = blk::Info {
        sectors: 77,
        sector_size: 512,
        read_only: true,
        max_io: 8,
    };
    assert_eq!(
        blk::info_bytes(&info).to_vec(),
        blk::encode_info(&info).unwrap().to_vec()
    );
}

#[test]
fn a_listing_built_entry_by_entry_is_the_encoded_page_and_fails_cleanly() {
    use std::collections::BTreeMap;
    use std::ops::Bound::Unbounded;
    let pids: BTreeMap<u32, ()> = (1..=300u32)
        .filter(|p| p % 3 != 0)
        .map(|p| (p, ()))
        .collect();
    let after = |from| pids.range((from, Unbounded)).map(|(k, _)| *k);
    for cookie in [&b""[..], b"50", b"meminfo", b"nonsense", b"99999"] {
        for page in [64usize, 1000, 4096] {
            // the page the entry-by-entry builder makes is the frame `encode_entries` makes of the same entries
            let mut entries: Vec<(bool, Vec<u8>)> = Vec::new();
            proto::procfs::root_visit(after, cookie, page / 4, &mut |d, n| {
                entries.push((d, n.to_vec()));
                true
            });
            let es: Vec<file::DirEntry<'_>> = entries
                .iter()
                .map(|(d, n)| file::DirEntry {
                    id: 0,
                    is_dir: *d,
                    is_link: false,
                    is_socket: false,
                    name: n,
                })
                .collect();
            let (want, n) = file::encode_entries(&es, page).unwrap();
            let (got, m) = proto::procfs::try_root_listing(after, cookie, page).unwrap();
            assert_eq!((got, m), (want, n), "cookie {cookie:?} page {page}");
        }
    }
    // a refused reservation is an error, not a short page, and the sweep finds no allocation that is not refused cleanly
    let s = sweep_eq(
        || (),
        |_| proto::procfs::try_root_listing(after, b"", 4096).map(|_| ()),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
    // one entry at a time: it stops at the byte bound
    let mut out = FVec::new();
    assert_eq!(
        file::push_entry(&mut out, 16, false, false, 0, b"abcd"),
        Ok(true)
    );
    assert_eq!(
        file::push_entry(&mut out, 16, false, false, 0, b"abcd"),
        Ok(false),
        "15 + 15 is over 16"
    );
    assert_eq!(out.len(), 15);
}

#[test]
fn the_startup_and_boot_image_builders_are_all_or_nothing() {
    let s = startup::Startup::with(
        &[b"prog", b"arg"],
        &[b"A=1"],
        &[(b".", 0)],
        &[(startup::Role::Stdin, 1)],
    )
    .unwrap();
    let want = s.encode_inline().unwrap().to_vec();
    let stats = sweep_eq(
        || (),
        |_| {
            let got = s.encode().map_err(|_| NoMemory)?;
            assert_eq!(got.bytes(), &want[..]);
            Ok::<(), NoMemory>(())
        },
        |_| (),
    );
    assert!(stats.refusals > 0, "{stats:?}");
    let files: [(&[u8], &[u8]); 2] = [(b"a", b"hi"), (b"bc", b"xyz")];
    let img = bootimg::build(&files).unwrap().to_vec();
    let stats = sweep_eq(
        || (),
        |_| {
            let got = bootimg::build(&files).map_err(|_| NoMemory)?;
            assert_eq!(&got[..], &img[..]);
            Ok::<(), NoMemory>(())
        },
        |_| (),
    );
    assert!(stats.refusals > 0, "{stats:?}");
    let stats = sweep_eq(
        || (),
        |_| {
            bootimg::parse(&img).map(|_| ()).map_err(|e| {
                assert_eq!(e, bootimg::BootImageError::NoMemory);
                NoMemory
            })
        },
        |_| (),
    );
    assert!(stats.refusals > 0, "{stats:?}");
}

/// memd's book: opening a scope, marking a job (two tables reserved before either is changed) and registering a pager are all-or-nothing.
#[test]
fn memd_book_operations_are_all_or_nothing() {
    use proto::memd::Book;
    fn state(b: &Book) -> (usize, usize, usize) {
        (b.scopes(), b.marks(), b.pagers())
    }
    let s = sweep_eq(Book::new, |b| b.open_scope(10, 1).map(|_| ()), state);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || {
            let mut b = Book::new();
            let id = b.open_scope(10, 1).unwrap();
            assert_eq!(id, 1.max(id));
            b
        },
        |b| {
            let scope = Some(b.next_scope_id() - 1);
            b.add_mark(77, 5, scope).map(|_| ())
        },
        state,
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || {
            let mut b = Book::new();
            b.open_scope(10, 1).unwrap();
            b
        },
        |b| {
            let scope = b.next_scope_id() - 1;
            b.pager_set(scope, 9, None, 4)
        },
        state,
    );
    assert!(s.refusals > 0, "{s:?}");
}
