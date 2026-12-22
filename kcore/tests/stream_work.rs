//! STR1: the work of the stream calls is in proportion to the bytes they move and independent of how many streams the VMO has (KLIM-style work counts, host).
//!
//! (1) The sections of a write of `n` bytes in chunks of at most 64 KiB (the kernel's chunk, `abi::stream::CHUNK`) grow with `n` (the steps one chunk takes are bounded by its pages, not by anything else
//! the VMO holds), and none copies more than one chunk. (2) With one stream on the VMO and with 10,000, a stream's seek, view, hold lookup and a chunk's write visit **no entry of any map**
//! (`kcore::fmap::visits`: a lookup by key steps over none), and take the same steps.
mod common;
use common::FakeMem;
use kcore::aspace::{FileAt, Put, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const CHUNK: usize = 64 * 1024;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
    nodes: kcore::hold::UnlinkedNodes,
}

fn world() -> W {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    let mut w = W {
        mm: Mm {
            db: FrameDb::new(4000, 200_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
        nodes: Default::default(),
    };
    // (STR18: the file's record is made when a stream or a maker first needs it, with a node made before the section)
    let mut node = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    w.vmos.file_rec_ensure(id.id, &mut node).unwrap();
    // (the VMO was made with one page: its content size is a page, and the tests below start from an empty file)
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, id.id, 0, 1, &mut at)
        .unwrap()
    {}
    w
}

/// The sections one chunk of `n` bytes takes, written at `off`.
fn sections(w: &mut W, off: Option<u64>, n: usize) -> usize {
    let data = vec![0x5au8; n];
    let mut at = FileAt::NEW;
    at.set_rights(true, true);
    let mut k = 0;
    loop {
        k += 1;
        if w.vmos
            .file_write_step(
                &mut w.mm,
                &mut w.jobs,
                w.id.id,
                Put {
                    off,
                    data: &data,
                    now: 2,
                    more: 0,
                },
                &mut at,
            )
            .unwrap()
            .is_some()
        {
            return k;
        }
        assert!(k < 10_000, "a chunk never ends");
    }
}

#[test]
fn the_sections_of_a_write_grow_with_its_bytes() {
    let mut w = world();
    let mut last = 0;
    for pages in [1usize, 4, 16] {
        let k = sections(&mut w, None, pages * 4096);
        assert!(
            k >= last,
            "{pages} pages took {k} sections, fewer than {last}"
        );
        // (a chunk of at most 64 KiB is 16 pages: a bounded number of sections for any chunk, each section's budget being its own)
        assert!(k <= 16 * pages + 2, "{pages} pages took {k} sections");
        last = k;
    }
    // (a long write is a sequence of chunks, each as the one above: the work is the chunks' sum)
    let one = sections(&mut w, None, CHUNK);
    let four: usize = (0..4).map(|_| sections(&mut w, None, CHUNK)).sum();
    assert!(
        four <= 4 * one + 4,
        "four chunks took {four} sections, one took {one}"
    );
}

#[test]
fn a_streams_calls_do_not_depend_on_how_many_streams_the_vmo_has() {
    let mut cost = Vec::new();
    for streams in [1usize, 10_000] {
        let mut w = world();
        let keys: Vec<u64> = (0..streams)
            .map(|_| {
                let node = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
                w.vmos.stream_new(w.id.id, (3, 0), (node, &mut 1)).unwrap()
            })
            .collect();
        let mid = keys[keys.len() / 2];
        let before = kcore::fmap::visits();
        let k = sections(&mut w, None, 8192);
        w.vmos.stream_set_seek(w.id.id, mid, 100);
        let _ = w.vmos.stream_view(w.id.id, mid).unwrap();
        w.vmos.stream_seek(w.id.id, mid, 1, 5).unwrap();
        let _ = w
            .vmos
            .stream_hold(w.id.id, mid, |st, _| st.is_free())
            .unwrap();
        let walked = kcore::fmap::visits() - before;
        assert_eq!(
            walked, 0,
            "{streams} streams: a call visited {walked} map entries"
        );
        cost.push(k);
    }
    assert_eq!(
        cost[0], cost[1],
        "the write's sections depend on the streams the VMO has"
    );
}

/// STR7: the close that ends a file's last holder outside its maker does work independent of how many other files there are: it changes the counts of its own VMO, posts one note (room made with
/// the file's record), and the memory worker's take pops it; none of it visits an entry of any map or looks at another file (with 1 and with 10,000 other files, each with a holder of its own).
#[test]
fn the_last_close_of_a_files_holders_does_not_depend_on_how_many_files_there_are() {
    use kcore::aspace::Hold;
    use kcore::object::ObjId;
    for others in [1usize, 10_000] {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        let mut mm = Mm {
            db: FrameDb::new(4000, 200_000),
            mem: FakeMem::default(),
        };
        let mut nodes = kcore::hold::UnlinkedNodes::default();
        let mut make = |vmos: &mut Vmos, n: u64| -> VmoRef {
            vmos.reserve_one().unwrap();
            let id = vmos
                .create_in(&mut jobs, 1, job, vmos.host_uids(1))
                .unwrap();
            let mut at = FileAt::NEW;
            while !vmos
                .set_content_size_step(&mut mm, &mut jobs, id.id, 0, 1, &mut at)
                .unwrap()
            {}
            // (STR18: the claim makes the file's record, with the node made before the section)
            let mut node = kcore::hold::HoldNodes::make(&mut nodes).unwrap();
            assert!(vmos
                .file_claim(id.id, ObjId::from_words([n + 1, 0]).unwrap(), &mut node)
                .unwrap()
                .is_some());
            assert_eq!(node, 0, "the record took the node");
            assert!(vmos.file_out_add(id.id, Hold::NONE));
            id
        };
        let files: Vec<VmoRef> = (0..others as u64 + 1).map(|n| make(&mut vmos, n)).collect();
        let target = files[files.len() / 2];
        let before = kcore::fmap::visits();
        vmos.file_out_drop(target.id, Hold::NONE);
        assert_eq!(vmos.file_counts(target.id), Some((0, 0, 0)));
        let (v, _) = vmos.take_holders().expect("the last close left its note");
        assert_eq!(
            v, target,
            "{others} other files: the note is the file's own"
        );
        assert!(
            vmos.take_holders().is_none(),
            "{others} other files: one note, no other file looked at"
        );
        assert_eq!(
            kcore::fmap::visits() - before,
            0,
            "{others} other files: the close visited a map entry"
        );
    }
}

/// STR15: the note names the file, not the maker. A maker dies with a note queued; a new object claims the file; the last holder goes: **one** note serves the new maker (the unclaim leaves the note's bit, so the last
/// close posts none of its own), `take_holders` names the maker as it is when the note is taken, and the level rises on it. A note taken while the file has no maker is passed over and clears its bit, so that
/// the next maker is told. (Negative control `fault-holders-unclaim-clears-pending`: the unclaim clears the bit, and the second close posts a second note.)
#[test]
fn a_note_queued_under_a_dead_maker_serves_the_next_one() {
    use kcore::aspace::Hold;
    use kcore::ipc::vmo_obj;
    use kcore::object::ObjId;
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    let mut mm = Mm {
        db: FrameDb::new(4000, 200_000),
        mem: FakeMem::default(),
    };
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    let mut at = FileAt::NEW;
    while !vmos
        .set_content_size_step(&mut mm, &mut jobs, id.id, 0, 1, &mut at)
        .unwrap()
    {}
    // (STR18: the file's record is made by the first thing that needs it: here a count of an outside holder, then a claim)
    vmos.file_rec_ensure(id.id, &mut 1).unwrap();
    let (a, b) = (
        ObjId::from_words([1, 0]).unwrap(),
        ObjId::from_words([2, 0]).unwrap(),
    );
    // (a size claims nothing; the maker is the first claim, which reads the count its own section sees)
    assert_eq!(vmos.file_server(id.id), None);
    assert!(vmos.file_out_add(id.id, Hold::NONE));
    assert_eq!(vmos.file_claim(id.id, a, &mut 1), Ok(Some(1)));
    assert_eq!(
        vmos.file_claim(id.id, b, &mut 1),
        Ok(None),
        "one maker a file"
    );
    // (the last holder goes: a note is queued for the maker; then the maker's object is destroyed with the note still queued)
    vmos.file_out_drop(id.id, Hold::NONE);
    assert_eq!(vmos.file_notes_queued(id.id), 1);
    vmos.file_unclaim(id.id, None);
    assert_eq!(vmos.file_server(id.id), None);
    assert_eq!(
        vmos.file_notes_queued(id.id),
        1,
        "the unclaim leaves the note"
    );
    // (a new maker claims, reads 0 and is up at once; a holder comes and goes: no second note, the first still serves)
    assert_eq!(vmos.file_claim(id.id, b, &mut 1), Ok(Some(0)));
    let mut flags = 0u8;
    kcore::holders::claim(&mut flags, 0);
    assert_ne!(flags & vmo_obj::NO_HOLDERS, 0);
    assert!(vmos.file_out_add(id.id, Hold::NONE));
    kcore::holders::settle(&mut flags, || vmos.file_outside(id.id), false);
    assert_eq!(
        flags & vmo_obj::NO_HOLDERS,
        0,
        "the holder lowers the level"
    );
    vmos.file_out_drop(id.id, Hold::NONE);
    assert_eq!(
        vmos.file_notes_queued(id.id),
        1,
        "one note for the file, whatever the deaths and claims"
    );
    let (v, o) = vmos.take_holders().expect("the note serves the new maker");
    assert_eq!((v.id, o), (id.id, b));
    kcore::holders::settle(&mut flags, || vmos.file_outside(id.id), true);
    assert_ne!(
        flags & vmo_obj::NO_HOLDERS,
        0,
        "the level rises on the new maker"
    );
    assert!(vmos.take_holders().is_none());
    // (a note taken while the file has no maker is passed over, and its bit is clear: the next maker is told)
    assert!(vmos.file_out_add(id.id, Hold::NONE));
    vmos.file_out_drop(id.id, Hold::NONE);
    assert_eq!(vmos.file_notes_queued(id.id), 1);
    vmos.file_unclaim(id.id, None);
    assert!(
        vmos.take_holders().is_none(),
        "no maker: the note is passed over"
    );
    assert_eq!(vmos.file_claim(id.id, a, &mut 1), Ok(Some(0)));
    assert!(vmos.file_out_add(id.id, Hold::NONE));
    vmos.file_out_drop(id.id, Hold::NONE);
    assert_eq!(
        vmos.file_notes_queued(id.id),
        1,
        "the bit was cleared by the pop: the next last close posts"
    );
    assert_eq!(
        vmos.take_holders().map(|(v, o)| (v.id, o)),
        Some((id.id, a))
    );
}
