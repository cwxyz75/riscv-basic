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
    let mut at = FileAt::NEW;
    at.set_node(kcore::hold::HoldNodes::make(&mut w.nodes).unwrap());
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
                w.vmos.stream_new(w.id.id, 3, 0, node).unwrap()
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
            at.set_node(kcore::hold::HoldNodes::make(&mut nodes).unwrap());
            while !vmos
                .set_content_size_step(&mut mm, &mut jobs, id.id, 0, 1, &mut at)
                .unwrap()
            {}
            assert!(vmos.file_claim(id.id, ObjId::from_words([n + 1, 0]).unwrap()));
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
