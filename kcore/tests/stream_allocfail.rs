//! STR1, STR14: every allocation of the content size's and the stream's records is failed in turn (`failalloc::sweep_eq`): the call is refused NO_MEMORY with nothing changed (the file
//! has no content size, or the one it had; the VMO has no stream), or it succeeds. **The hold node's own allocation is swept too** (STR14): the node is made before the record's section and
//! given back (retired) when the record is not made, so a refusal leaves no node behind either. The kernel's own heap for a vector (`kernel/src/user/stream.rs`) is not reached from the host.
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

/// The first content size, as the kernel makes it: the node first (outside the section), given to the step, and retired if the step did not use it.
fn set_size(w: &mut W, bytes: u64) -> Result<bool, VmoError> {
    let node = if w.vmos.has_file(w.id.id) {
        0
    } else {
        w.g.try_make_hold().ok_or(VmoError::NoMemory)?
    };
    let mut at = FileAt::NEW;
    at.set_node(node);
    let r = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, bytes, 1, &mut at);
    if at.unused_node() != 0 {
        w.g.retire_hold(at.unused_node());
    }
    r
}

/// A stream, as `ksys::stream::create_in` makes it: the node first, retired if the record is not made.
fn new_stream(w: &mut W) -> Result<u64, VmoError> {
    let node = w.g.try_make_hold().ok_or(VmoError::NoMemory)?;
    let r = w.vmos.stream_new(w.id.id, 3, 0, node);
    if r.is_err() {
        w.g.retire_hold(node);
    }
    r
}

#[test]
fn the_first_content_size_is_made_or_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(
        world,
        |w| set_size(w, 100),
        |w| {
            (
                w.vmos.file_content(w.id.id).map(|c| c.0),
                w.vmos.has_file(w.id.id),
                w.g.live_holds(),
            )
        },
    );
    assert!(stats.points > 0 && stats.refusals > 0, "{stats:?}");
}

#[test]
fn a_stream_is_made_or_refused_with_nothing_changed() {
    let stats = failalloc::sweep_eq(
        || {
            let mut w = world();
            assert_eq!(set_size(&mut w, 100), Ok(true));
            w
        },
        new_stream,
        |w| (w.vmos.stream_view(w.id.id, 1).is_some(), w.g.live_holds()),
    );
    assert!(stats.points > 0 && stats.refusals > 0, "{stats:?}");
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

/// The node on demand (the kernel's `vmo_set_content_size`): a call that asks for a node only when the file's record is to be made takes no extra section for a VMO that has its record
/// (the step never says it needs one), and for a VMO that has none the first section answers "not done" with `take_needs_node`, the caller makes the node outside the section, and the
/// second section makes the record with it (nothing the first did is done twice).
#[test]
fn a_node_is_asked_for_by_the_first_size_alone() {
    let mut w = world();
    let mut at = FileAt::NEW;
    at.wants_node();
    let first = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 100, 1, &mut at);
    assert_eq!(first, Ok(false), "no node yet: the step asks for one");
    assert!(at.take_needs_node());
    assert!(!w.vmos.has_file(w.id.id), "nothing was made");
    assert!(!at.take_needs_node(), "asked once");
    at.set_node(w.g.make_hold());
    let second = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 100, 1, &mut at);
    assert_eq!(second, Ok(true));
    assert!(w.vmos.has_file(w.id.id));
    assert_eq!(at.unused_node(), 0, "the record took the node");
    assert_eq!(w.g.live_holds(), 1);
    // (a later size of the same VMO never asks)
    let mut at = FileAt::NEW;
    at.wants_node();
    let third = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 200, 2, &mut at);
    assert_eq!(third, Ok(true));
    assert!(!at.take_needs_node());
    assert_eq!(w.g.live_holds(), 1, "no node made for it");
}

/// A node that cannot be made leaves a VMO that was to get its first content size exactly as it was: the step asks before it changes anything (the size, the charge), and the
/// refusal is `NoMemory`. The driver is the kernel's loop (`set_size_run`): the step, then `FileAt::provide_node` outside the section.
#[test]
fn no_node_for_the_first_size_changes_nothing() {
    struct None_;
    impl kcore::hold::HoldNodes for None_ {
        fn make(&mut self) -> Option<kcore::sched::Tid> {
            None
        }
        fn retire(&mut self, _: kcore::sched::Tid) {}
    }
    let mut w = world();
    // (a size past the VMO's own, which a resizable VMO is grown to: the growth is what must not happen)
    let big = 40 * 4096;
    let pages = w.vmos.pages(w.id.id).unwrap();
    let charged = w.jobs.dirty_paid(JobId::ROOT);
    let mut at = FileAt::NEW;
    at.wants_node();
    let first = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, big, 1, &mut at);
    assert_eq!(first, Ok(false));
    assert_eq!(at.provide_node(&mut None_), Err(VmoError::NoMemory));
    assert_eq!(
        w.vmos.pages(w.id.id).unwrap(),
        pages,
        "the VMO was not grown"
    );
    assert!(!w.vmos.has_file(w.id.id));
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), charged);
    assert_eq!(at.unused_node(), 0);
    // (and with a node the same call grows and sets the size)
    let mut at = FileAt::NEW;
    at.wants_node();
    let mut nodes = kcore::hold::UnlinkedNodes::default();
    loop {
        let done = w
            .vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, big, 1, &mut at)
            .unwrap();
        if done {
            break;
        }
        at.provide_node(&mut nodes).unwrap();
    }
    assert!(w.vmos.pages(w.id.id).unwrap() >= 40);
}
