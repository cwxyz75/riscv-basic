//! STR1, STR14, STR18: every allocation of the file record's and the stream's records is failed in turn (`failalloc::sweep_eq`): the call is refused NO_MEMORY with nothing changed (the VMO has no
//! file record, or the one it had; no stream), or it succeeds. **The hold node's own allocation is swept too** (STR14): the node is made before the record's section and
//! given back (retired) when the record is not made, so a refusal leaves no node behind either. STR18: the record is made when a stream, a grant or a maker first needs it, never by a content size. The kernel's own heap for a vector (`kernel/src/user/stream.rs`) is not reached from the host.
mod common;
use common::FakeMem;
use kcore::aspace::{FileAt, VmoError, VmoRef, Vmos};
use kcore::donate::host::HostGraph;
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
    /// The donation graph the hold nodes are made in (the host's `HoldNodes`).
    g: HostGraph,
}

fn world() -> W {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_in(&mut jobs, 4, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    W {
        mm: Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
        g: HostGraph::new(),
    }
}

/// A content size: no record, no node (STR18).
fn set_size(w: &mut W, bytes: u64) -> Result<bool, VmoError> {
    let mut at = FileAt::NEW;
    w.vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, bytes, 1, &mut at)
}

/// The file record, as the kernel's callers make it (`rec_node_for` and the section): the node first when the VMO has none, the record in the section, and the node retired if it was not taken.
fn ensure(w: &mut W) -> Result<bool, VmoError> {
    let mut node = if w.vmos.has_file(w.id.id) {
        0
    } else {
        w.g.try_make_hold().ok_or(VmoError::NoMemory)?
    };
    let r = w.vmos.file_rec_ensure(w.id.id, &mut node);
    if node != 0 {
        w.g.retire_hold(node);
    }
    r
}

/// A stream, as `ksys::stream::create_in` makes it: the stream's node and the record's first, both retired if they are not taken.
fn new_stream(w: &mut W) -> Result<u64, VmoError> {
    let mut rec = if w.vmos.has_file(w.id.id) {
        0
    } else {
        w.g.try_make_hold().ok_or(VmoError::NoMemory)?
    };
    let Some(node) = w.g.try_make_hold() else {
        if rec != 0 {
            w.g.retire_hold(rec);
        }
        return Err(VmoError::NoMemory);
    };
    let r = w.vmos.stream_new(w.id.id, (3, 0), (node, &mut rec));
    if r.is_err() {
        w.g.retire_hold(node);
    }
    if rec != 0 {
        w.g.retire_hold(rec);
    }
    r
}

#[test]
fn the_file_record_is_made_or_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(world, ensure, |w| {
        (w.vmos.has_file(w.id.id), w.g.live_holds())
    });
    assert!(stats.points > 0 && stats.refusals > 0, "{stats:?}");
}

#[test]
fn a_stream_on_a_fresh_vmo_makes_its_record_or_is_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(world, new_stream, |w| {
        (
            w.vmos.stream_view(w.id.id, 1).is_some(),
            w.vmos.has_file(w.id.id),
            w.g.live_holds(),
        )
    });
    assert!(stats.points > 0 && stats.refusals > 0, "{stats:?}");
}

#[test]
fn a_stream_is_made_or_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(
        || {
            let mut w = world();
            assert_eq!(ensure(&mut w), Ok(true));
            w
        },
        new_stream,
        |w| (w.vmos.stream_view(w.id.id, 1).is_some(), w.g.live_holds()),
    );
    assert!(stats.points > 0 && stats.refusals > 0, "{stats:?}");
}

#[test]
fn a_content_size_makes_no_record_and_no_node() {
    let mut w = world();
    assert_eq!(set_size(&mut w, 100), Ok(true));
    assert!(!w.vmos.has_file(w.id.id));
    assert_eq!(w.g.live_holds(), 0);
    assert_eq!(w.vmos.file_content(w.id.id).map(|c| c.0), Some(100));
}

/// A growth of the content size past the VMO's pages grows the VMO, which the machine's commit may refuse: NO_MEMORY, and the content and the file are as they were (the call makes no record to unmake).
#[test]
fn a_content_growth_is_made_or_refused_with_nothing_changed() {
    let mut w = world();
    assert_eq!(set_size(&mut w, 100), Ok(true));
    // (a machine with no commit left: the growth is refused, and a growth inside the VMO's pages is not a growth of the VMO)
    w.jobs.set_commit_limit(0);
    assert_eq!(set_size(&mut w, 70 * 4096), Err(VmoError::NoMemory));
    assert_eq!(w.vmos.file_content(w.id.id).map(|c| c.0), Some(100));
    assert!(!w.vmos.has_file(w.id.id));
    assert_eq!(set_size(&mut w, 3 * 4096), Ok(true));
    assert_eq!(w.vmos.file_content(w.id.id).map(|c| c.0), Some(3 * 4096));
}

#[test]
fn a_growing_write_is_made_or_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(
        || {
            let mut w = world();
            assert_eq!(set_size(&mut w, 100), Ok(true));
            w
        },
        |w| -> Result<(usize, u64), VmoError> {
            let mut at = FileAt::NEW;
            static DATA: [u8; 6 * 4096] = [9; 6 * 4096];
            let data = &DATA[..];
            loop {
                let put = kcore::aspace::Put {
                    off: Some(0),
                    data,
                    now: 2,
                    more: 0,
                };
                if let Some(x) =
                    w.vmos
                        .file_write_step(&mut w.mm, &mut w.jobs, w.id.id, put, &mut at)?
                {
                    return Ok(x);
                }
            }
        },
        |w| w.vmos.file_content(w.id.id).map(|c| c.0),
    );
    assert!(stats.points > 0, "{stats:?}");
}
