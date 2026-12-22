//! STR18 (review item 3): the two gates over every kind of VMO a program can hold, as one table. Each row is a kind; the columns are what a READ stream, a WRITE stream,
//! `vmo_set_content_size`, `pager_attach_grants`, a view and a maker's claim answer for it. The gates are `Vmos::stream_gate` (READ: device memory refused; WRITE: the kinds that are
//! not ordinary memory refused `NotFile`, a read-only child `ReadOnly`, device memory `Device`), `set_content_size_step` and `attach_grants` (the write gate); a view and a claim have no gate
//! (SYSCALLS: "views and makers are not gated"; STR20 decides).
//!
//! The kinds: a plain VMO, a RESIZABLE one, a RESERVE one, a private child, a read-only child, a RESERVE VMO a snapshot was taken of (its "RESERVE child" shape), a pager's VMO that is not a file, a file VMO a pager made, a child of a pager's
//! VMO (a pager above it), a LARGE VMO, a DMA VMO and device memory. (A hidden node has no handle.)
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, FileAt, VmoError, VmoRef, Vmos, BLOCK_PAGES};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::Mm;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
}

impl W {
    fn new() -> W {
        let jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        W {
            mm: Mm {
                db: FrameDb::new(3000, 100_000),
                mem: FakeMem::default(),
            },
            vmos: Vmos::new(),
            jobs,
            job,
        }
    }
    fn plain(&mut self, pages: u64) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        let id = self
            .vmos
            .create_born(
                &mut self.jobs,
                (pages, pages * 4096, 5),
                (self.job, false),
                self.vmos.host_uids(1),
            )
            .unwrap();
        // (written, so that a child of it has something to show)
        self.vmos
            .write(&mut self.mm, &mut self.jobs, id.id, 0, &[1u8; 100])
            .unwrap();
        id
    }
    fn child(&mut self, src: VmoRef, writable: bool) -> VmoRef {
        self.child_of(src, writable, ChildMode::Private)
    }
    fn child_of(&mut self, src: VmoRef, writable: bool, mode: ChildMode) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare_as(
                &mut self.jobs,
                src.id,
                0,
                2,
                self.job,
                mode,
                writable,
                self.vmos.host_uids(2),
            )
            .unwrap();
        // (an unaligned length: its content size is its own)
        self.vmos.child_born(c.id, 5000, 5);
        self.vmos
            .child_attach(&mut self.jobs, c.id, src.id, 0, 2, mode);
        c
    }
}

/// What each call answers for a kind: `Ok(())` or the error.
#[derive(Debug, PartialEq)]
struct Row {
    read: Result<(), VmoError>,
    write: Result<(), VmoError>,
    size: Result<(), VmoError>,
    grants: Result<(), VmoError>,
    view: Result<(), VmoError>,
    maker: Result<(), VmoError>,
}

fn ok() -> Result<(), VmoError> {
    Ok(())
}

fn probe(w: &mut W, v: VmoRef) -> Row {
    // (`pager_attach_grants` needs a VMO that can grow, so every kind that can be one is: the gate's answer is what the table shows)
    w.vmos.set_resizable(v.id);
    let read = w.vmos.stream_gate(v.id, false);
    let write = w.vmos.stream_gate(v.id, true);
    // (to its own size: the answer is the gate's, and nothing changes)
    let now = w.vmos.file_content(v.id).map_or(0, |c| c.0);
    let mut at = FileAt::NEW;
    let size = loop {
        match w
            .vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, v.id, now, 7, &mut at)
        {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(e) => break Err(e),
        }
    };
    let mut node = 1;
    let grants = w
        .vmos
        .attach_grants(v.id, (1, ObjId::NONE), (77, &mut node));
    // (a view's count and a maker's claim make the record where there is none and are not gated)
    let mut node = 2;
    let view = w.vmos.file_rec_ensure(v.id, &mut node).map(|_| ());
    let mut node = 3;
    let maker = w.vmos.file_claim(v.id, ObjId::NONE, &mut node).map(|_| ());
    Row {
        read,
        write,
        size,
        grants,
        view,
        maker,
    }
}

fn all_ok() -> Row {
    Row {
        read: ok(),
        write: ok(),
        size: ok(),
        grants: ok(),
        view: ok(),
        maker: ok(),
    }
}

fn refused(e: VmoError) -> Row {
    Row {
        read: ok(),
        write: Err(e),
        size: Err(e),
        grants: Err(e),
        view: ok(),
        maker: ok(),
    }
}

#[test]
fn every_kind_answers_the_two_gates_the_same_way_in_every_call() {
    // plain, resizable, reserve: files
    let mut w = W::new();
    let v = w.plain(4);
    assert_eq!(probe(&mut w, v), all_ok(), "a plain VMO");
    let mut w = W::new();
    let v = w.plain(4);
    w.vmos.set_resizable(v.id);
    assert_eq!(probe(&mut w, v), all_ok(), "a resizable VMO");
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let v = w
        .vmos
        .create_with(&mut w.jobs, 4, w.job, true, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(probe(&mut w, v), all_ok(), "a RESERVE VMO");

    // a private child of unaligned length: a file; a read-only child: read, and refused to write
    let mut w = W::new();
    let p = w.plain(4);
    let c = w.child(p, true);
    assert_eq!(probe(&mut w, c), all_ok(), "a private child");
    let mut w = W::new();
    let p = w.plain(4);
    let c = w.child(p, false);
    assert_eq!(
        probe(&mut w, c),
        refused(VmoError::ReadOnly),
        "a read-only child"
    );

    // a RESERVE child: not a file
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let p = w
        .vmos
        .create_with(&mut w.jobs, 4, w.job, true, w.vmos.host_uids(1))
        .unwrap();
    // (a RESERVE VMO that a SNAPSHOT was taken of has a hidden node over it: its pages are credited page by page when it is cut, which a content size does not do)
    let _snapshot = w.child_of(p, true, ChildMode::Snapshot);
    assert_eq!(
        probe(&mut w, p),
        refused(VmoError::NotFile),
        "a RESERVE VMO under a snapshot"
    );

    // a pager's VMO that is not a file, a file a pager made, and a child of the first (a pager above it)
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let _ = w.vmos.reserve_pager_note();
    let p = w
        .vmos
        .create_pager_in(&mut w.jobs, 4, w.job, (1, None), 7, w.vmos.host_uids(1));
    assert_eq!(
        probe(&mut w, p),
        refused(VmoError::NotFile),
        "a pager's VMO without FILE"
    );
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let node = 9;
    let f = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            w.job,
            (1, None),
            7,
            (5000, 5),
            w.vmos.host_uids(1),
            node,
        )
        .unwrap();
    let r = probe(&mut w, f);
    assert_eq!(
        (&r.read, &r.write, &r.size),
        (&ok(), &ok(), &ok()),
        "a file a pager made"
    );
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let _ = w.vmos.reserve_pager_note();
    let p = w
        .vmos
        .create_pager_in(&mut w.jobs, 4, w.job, (1, None), 7, w.vmos.host_uids(1));
    let c = w.child(p, true);
    assert_eq!(
        probe(&mut w, c),
        refused(VmoError::NotFile),
        "a child of a pager's VMO"
    );

    // LARGE and DMA: read, and not written or grown (they have no gate of their own for a view or a claim)
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let l = w
        .vmos
        .create_large_in(
            &mut w.mm,
            &mut w.jobs,
            BLOCK_PAGES,
            w.job,
            w.vmos.host_uids(1),
        )
        .unwrap();
    assert_eq!(probe(&mut w, l), refused(VmoError::NotFile), "a LARGE VMO");
    let mut w = W::new();
    let d = w
        .vmos
        .create_dma_in(&mut w.mm, &mut w.jobs, 2, w.job, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(probe(&mut w, d), refused(VmoError::NotFile), "a DMA VMO");

    // device memory: neither read nor written; its view and claim are not gated either
    let mut w = W::new();
    let dev = w
        .vmos
        .create_physical(&mut w.jobs, 0x10001, 2, w.vmos.host_uids(1));
    assert_eq!(
        probe(&mut w, dev),
        Row {
            read: Err(VmoError::Device),
            write: Err(VmoError::Device),
            size: Err(VmoError::Device),
            grants: Err(VmoError::Device),
            view: ok(),
            maker: ok(),
        },
        "device memory"
    );
}
