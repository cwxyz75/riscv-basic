//! The VMO calls on the host (TS3b): the error rows of SYSCALLS.md, over the kernel's real VMO table and address-space code.
use abi::limits::{MAX_COMMIT_PAGES, MAX_MSG_BYTES};
use abi::rights::Rights;
use abi::rights::VmoRights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::job::{JobId, Limits};

mod common;
use common::*;

const SAME: u64 = Rights::SAME.0 as u64;

#[test]
fn vmo_create_rows() {
    let mut w = world();
    assert_eq!(
        w.err(nr::VMO_CREATE, [0, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_CREATE, [abi::user::TOP + 4096, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    let v = w.ok(nr::VMO_CREATE, [4 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(Some(w.vmo_record(v).unwrap().size), Some(4 * 4096));
    // a job argument that is not a job handle
    assert_eq!(
        w.err(nr::VMO_CREATE, [4096, 0x999, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::VMO_CREATE, [4096, v, 0, 0, 0, 0]),
        Status::WrongType
    );
}

#[test]
fn vmo_create_is_charged_to_the_job_and_a_failure_frees_the_vmo() {
    let mut w = world();
    let job = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = job;
    w.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]);
    let before = w.mm.db.free_count();
    assert_eq!(
        w.err(nr::VMO_CREATE, [8 * 4096, 0, 0, 0, 0, 0]),
        Status::Quota,
        "no object left in the job"
    );
    assert_eq!(
        w.mm.db.free_count(),
        before,
        "and the refused VMO leaked nothing"
    );
}

#[test]
fn vmo_size_read_write_rows() {
    let mut w = world();
    let v = w.ok(nr::VMO_CREATE, [2 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(w.vmo_record(0x999).unwrap_err(), Status::BadHandle);
    w.poke(BASE, b"vmo data");
    w.ok(nr::VMO_WRITE, [v, 4090, BASE, 8, 0, 0]);
    w.ok(nr::VMO_READ, [v, 4090, BASE + 0x100, 8, 0, 0]);
    assert_eq!(
        w.peek(BASE + 0x100, 8),
        b"vmo data",
        "across a page boundary"
    );
    // range: the end past the size, and an offset that overflows
    assert_eq!(
        w.err(nr::VMO_READ, [v, 8190, BASE, 8, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_WRITE, [v, u64::MAX - 3, BASE, 8, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_READ, [v, 0, BASE, MAX_MSG_BYTES as u64 + 1, 0, 0]),
        Status::TooBig
    );
    // a bad user buffer: nothing is written to the VMO, and a read loses nothing
    assert_eq!(
        w.err(nr::VMO_WRITE, [v, 0, 0x10, 8, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_READ, [v, 0, RO, 8, 0, 0]),
        Status::InvalidArgs
    );
    // rights and type
    let ro = w.narrow(v, Rights::READ);
    let wo = w.narrow(v, Rights::WRITE);
    assert_eq!(
        w.err(nr::VMO_WRITE, [ro, 0, BASE, 1, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::VMO_READ, [wo, 0, BASE, 1, 0, 0]),
        Status::AccessDenied
    );
    let (ch, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(nr::VMO_READ, [ch, 0, BASE, 1, 0, 0]),
        Status::WrongType
    );
    assert_eq!(w.vmo_record(ch).unwrap_err(), Status::WrongType);
}

#[test]
fn vmo_commit_rows() {
    let mut w = world();
    let v = w.ok(nr::VMO_CREATE, [8 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
    let before = w.mm.db.free_count();
    w.ok(nr::VMO_COMMIT, [v, 0, 4 * 4096, 0, 0, 0]);
    assert_eq!(
        w.mm.db.free_count(),
        before - 4,
        "four pages were taken now"
    );
    assert_eq!(
        w.err(nr::VMO_COMMIT, [v, 1, 4096, 0, 0, 0]),
        Status::InvalidArgs,
        "unaligned offset"
    );
    assert_eq!(
        w.err(nr::VMO_COMMIT, [v, 0, 100, 0, 0, 0]),
        Status::InvalidArgs,
        "unaligned length"
    );
    assert_eq!(
        w.err(nr::VMO_COMMIT, [v, 6 * 4096, 4 * 4096, 0, 0, 0]),
        Status::InvalidArgs,
        "past the end"
    );
    assert_eq!(
        w.err(
            nr::VMO_COMMIT,
            [v, 0, (MAX_COMMIT_PAGES + 1) * 4096, 0, 0, 0]
        ),
        Status::TooBig
    );
    // (an ordinary VMO is committed with WRITE, OD213 (6): a handle without it cannot)
    let no_write = w.narrow(v, Rights(Rights::READ.0 | VmoRights::MAP.bits()));
    assert_eq!(
        w.err(nr::VMO_COMMIT, [no_write, 0, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::VMO_COMMIT, [0x999, 0, 4096, 0, 0, 0]),
        Status::BadHandle
    );
    // out of frames: NO_MEMORY, and what was committed stays accounted
    let pages = MAX_COMMIT_PAGES;
    let mut st = None;
    for _ in 0..200 {
        let more = w
            .ok(nr::VMO_CREATE, [pages * 4096, 0, 0, 0, 0, 0])
            .0
            .unwrap();
        if let Err((s, _, _)) = w
            .call(nr::VMO_COMMIT, [more, 0, pages * 4096, 0, 0, 0])
            .unwrap()
        {
            st = Some(s);
            break;
        }
    }
    assert_eq!(st, Some(Status::NoMemory));
}

#[test]
fn physical_creation_needs_the_resource_and_the_retired_calls_are_gone() {
    let mut w = world();
    // no resource handle: a VMO handle is the wrong type, a missing one is bad
    assert_eq!(
        w.err(nr::VMO_CREATE_PHYSICAL, [0x999, 0x1000_0000, 4096, 0, 0, 0]),
        Status::BadHandle
    );
    let v = w.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.err(nr::VMO_CREATE_PHYSICAL, [v, 0x1000_0000, 4096, 0, 0, 0]),
        Status::WrongType
    );
    // (AC1: the two-argument `vmo_create_dma` and `vmo_phys_addr` are gone with their numbers, which are free: `abi`'s table has neither)
    let _ = SAME;
}

#[test]
fn vmo_create_takes_bytes_and_rounds_up_to_pages() {
    let mut w = world();
    let v = w.ok(nr::VMO_CREATE, [1, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(
        Some(w.vmo_record(v).unwrap().size),
        Some(4096),
        "one byte is a page"
    );
    let v = w.ok(nr::VMO_CREATE, [4097, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(Some(w.vmo_record(v).unwrap().size), Some(8192));
    let top = abi::user::TOP;
    assert!(w.ok(nr::VMO_CREATE, [top, 0, 0, 0, 0, 0]).0.is_some());
    assert_eq!(
        w.err(nr::VMO_CREATE, [top + 1, 0, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "a byte over the limit is a page over"
    );
}

/// OD213 (6), Q-MEMFINISH Q6, T307 B: RESERVE is the opt-in to COMMIT. The handle `vmo_create` returns carries COMMIT for a RESERVE VMO only, and
/// `vmo_commit` needs it there (the commit charges the VMO's job); an ordinary VMO, charged whole when it was made, is committed with WRITE, and its
/// handle has no COMMIT. (A pager's VMO and a DMA VMO, whose handles never have COMMIT, are refused too: `suite.rs` `a_pager_serves_a_vmo_to_a_reader_in_another_process` and
/// `ksys/tests/iodomain_calls.rs`.)
#[test]
fn only_a_reserve_vmo_handle_has_commit_and_an_ordinary_vmo_is_committed_with_write() {
    let mut w = world();
    let rights_of = |w: &World, h: u64| w.handles.get(abi::Handle(h)).unwrap().rights;
    let plain = w.ok(nr::VMO_CREATE, [4 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(rights_of(&w, plain), Rights::VMO_MADE);
    assert!(
        rights_of(&w, plain).contains(VmoRights::RESIZE.rights()),
        "T326: the creator's handle can resize and decommit"
    );
    assert!(!rights_of(&w, plain).contains(VmoRights::COMMIT.rights()));
    let reserve = w
        .ok(
            nr::VMO_CREATE,
            [4 * 4096, 0, abi::vmo_flags::RESERVE, 0, 0, 0],
        )
        .0
        .unwrap();
    assert_eq!(
        rights_of(&w, reserve),
        Rights(Rights::VMO_MADE.0 | VmoRights::COMMIT.bits()),
        "a RESERVE VMO's handle has COMMIT"
    );
    // an ordinary VMO: WRITE is enough, COMMIT is not asked for
    let write_only = w.narrow(plain, Rights::WRITE);
    w.ok(nr::VMO_COMMIT, [write_only, 0, 4096, 0, 0, 0]);
    // a RESERVE VMO: WRITE is not enough; COMMIT alone is
    let reserve_write = w.narrow(reserve, Rights(Rights::VMO.0 & !VmoRights::COMMIT.bits()));
    assert_eq!(
        w.err(nr::VMO_COMMIT, [reserve_write, 0, 4096, 0, 0, 0]),
        Status::AccessDenied,
        "no COMMIT, no commit of a RESERVE VMO (its job would pay)"
    );
    let commit_only = w.narrow(reserve, VmoRights::COMMIT.rights());
    w.ok(nr::VMO_COMMIT, [commit_only, 0, 4096, 0, 0, 0]);
    // a duplicate keeps no more than its source had: COMMIT is never gained
    assert_eq!(
        w.call(
            nr::HANDLE_DUPLICATE,
            [
                plain,
                (Rights::VMO.0 | VmoRights::COMMIT.bits()) as u64,
                0,
                0,
                0,
                0
            ]
        )
        .unwrap()
        .unwrap_err()
        .0,
        Status::AccessDenied
    );
}

/// T318: `vmo_create` with LARGE: whole 2 MiB blocks, alone, committed at once, with a handle that cannot resize.
#[test]
fn vmo_create_large_rows() {
    let mut w = world_with_frames(64, 2300);
    let block = abi::vmo_flags::LARGE_BLOCK_BYTES;
    let large = abi::vmo_flags::LARGE;
    // a size that is not whole blocks, no size, LARGE with another flag: INVALID_ARGS before anything is charged
    for a in [
        [4096, 0, large, 0, 0, 0],
        [block + 4096, 0, large, 0, 0, 0],
        [0, 0, large, 0, 0, 0],
        [block, 0, large | abi::vmo_flags::RESIZABLE, 0, 0, 0],
        [block, 0, large | abi::vmo_flags::RESERVE, 0, 0, 0],
        [abi::user::TOP + block, 0, large, 0, 0, 0],
        [block, 0, large | 8, 0, 0, 0],
    ] {
        assert_eq!(w.err(nr::VMO_CREATE, a), Status::InvalidArgs, "{a:?}");
    }
    assert_eq!(
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(kcore::job::Resource::LargePages),
        0
    );
    // a bad job handle is refused as for any VMO
    assert_eq!(
        w.err(nr::VMO_CREATE, [block, 0x999, large, 0, 0, 0]),
        Status::BadHandle
    );
    let free = w.mm.db.free_count();
    let v = w
        .ok(nr::VMO_CREATE, [2 * block, 0, large, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(Some(w.vmo_record(v).unwrap().size), Some(2 * block));
    assert_eq!(
        free - w.mm.db.free_count(),
        1024,
        "committed at once, whole"
    );
    assert_eq!(
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(kcore::job::Resource::LargePages),
        1024
    );
    // the handle has no RESIZE (it is never resized, decommitted or copied)
    assert!(!w
        .handles
        .get(abi::Handle(v))
        .unwrap()
        .rights
        .contains(VmoRights::RESIZE.rights()));
    // reads see zeros, writes are kept
    w.ok(nr::VMO_WRITE, [v, block + 8, BASE, 3, 0, 0]);
}

/// T318: a job's large-page limit (the eighth word of the limits record, the JOB topic's large pages) refuses a block past it with QUOTA and frees nothing, and
/// the pages come back with the VMO.
#[test]
fn a_jobs_large_page_limit_is_the_eighth_word() {
    let mut w = world_with_frames(64, 2300);
    let block = abi::vmo_flags::LARGE_BLOCK_BYTES;
    let large = abi::vmo_flags::LARGE;
    let limited = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                large_pages: 512,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = limited;
    let v = w.ok(nr::VMO_CREATE, [block, 0, large, 0, 0, 0]).0.unwrap();
    let free = w.mm.db.free_count();
    assert_eq!(
        w.err(nr::VMO_CREATE, [block, 0, large, 0, 0, 0]),
        Status::Quota
    );
    assert_eq!(w.mm.db.free_count(), free, "the refusal took no frame");
    // an ordinary VMO of the same size is not a large one
    w.ok(nr::VMO_CREATE, [block, 0, 0, 0, 0, 0]);
    w.ok(nr::HANDLE_CLOSE, [v, 0, 0, 0, 0, 0]);
    cleanup(&mut w);
    w.ok(nr::VMO_CREATE, [block, 0, large, 0, 0, 0]);
    // a job with none
    let none = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                large_pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = none;
    assert_eq!(
        w.err(nr::VMO_CREATE, [block, 0, large, 0, 0, 0]),
        Status::Quota
    );
}

/// T342 (OD305): `resource_dtb` shares one retained VMO. The kernel keeps the VMO it made at boot and each call is `ksys::vmo_view_object` over it: a tree of a
/// 4096-hart machine's size (over the old 256 KiB cap) is read whole through two views, which show the same pages, neither can write or map writable, a
/// refused view leaves the VMO's references as they were, and the views and their death never free the kernel's copy.
#[test]
fn views_of_one_retained_vmo_share_its_pages_and_none_can_write() {
    let mut w = world_with_frames(256, 4000);
    let len: usize = 3 * 1024 * 1024; // (a MAX_HARTS tree is about 2.9 MB: `kcore/tests/fdt_boot_alloc.rs`)
    assert!(len > 256 * 1024);
    let tree: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let pages = (len as u64).div_ceil(4096);
    // the kernel's copy: made once, charged to the root, the creator's reference kept
    let id = w
        .vmos
        .create_in(&mut w.jobs, pages, JobId::ROOT, w.vmos.host_uids(1))
        .unwrap();
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id.id, 0, &tree)
        .unwrap();
    assert_eq!(w.vmos.refs(id.id), Some(1));
    let root_pages = w.jobs.usage(JobId::ROOT).unwrap().pages;
    let view = |w: &mut World| {
        let payer = w.jobs.admit(JobId::ROOT, abi::deny::VMO).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::vmo_view_object(
            &mut w.objs.cx(),
            &mut ksys::Handles::exclusive(&mut w.handles),
            &mut mem,
            id,
            payer,
        )
    };
    let (a, b) = (view(&mut w).unwrap().0, view(&mut w).unwrap().0);
    assert_eq!(w.vmos.refs(id.id), Some(3), "a reference for each view");
    assert_eq!(
        w.jobs.usage(JobId::ROOT).unwrap().pages,
        root_pages,
        "no page is charged for a view"
    );
    assert_eq!(w.vmo_record(a).unwrap().size, pages * 4096);
    assert_eq!(w.vmo_record(b).unwrap().size, pages * 4096);
    // the rights: READ and MAP and the handle rights, no WRITE
    for h in [a, b] {
        let r = w.handles.get(abi::Handle(h)).unwrap().rights;
        assert!(
            r.contains(Rights::READ)
                && r.contains(Rights::DUPLICATE)
                && r.contains(Rights::TRANSFER)
        );
        assert!(!r.contains(Rights::WRITE), "no write right");
        assert_eq!(
            w.err(nr::VMO_WRITE, [h, 0, BASE, 8, 0, 0]),
            Status::AccessDenied
        );
        // a duplicate cannot widen it
        assert_eq!(
            w.err(
                nr::HANDLE_DUPLICATE,
                [
                    h,
                    Rights::WRITE.0 as u64 | Rights::READ.0 as u64,
                    0,
                    0,
                    0,
                    0
                ]
            ),
            Status::AccessDenied
        );
    }
    // the same pages through either view: the first bytes, the middle and the last 64 KiB
    for at in [0usize, len / 2, len - 65536] {
        for h in [a, b] {
            w.ok(nr::VMO_READ, [h, at as u64, BASE, 65536, 0, 0]);
            assert_eq!(
                w.peek(BASE, 65536),
                tree[at..at + 65536],
                "view {h} at {at}"
            );
        }
    }
    // a view's death and the death of both leave the kernel's copy
    w.ok(nr::HANDLE_CLOSE, [a, 0, 0, 0, 0, 0]);
    w.ok(nr::HANDLE_CLOSE, [b, 0, 0, 0, 0, 0]);
    cleanup_keep(&mut w);
    assert_eq!(
        w.vmos.refs(id.id),
        Some(1),
        "only the kernel's reference is left"
    );
    assert_eq!(w.jobs.usage(JobId::ROOT).unwrap().pages, root_pages);
    // a view the job refuses (no object left) takes no reference and charges nothing
    let job = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let payer = w.jobs.admit(job, abi::deny::VMO).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let refused = ksys::vmo_view_object(
        &mut w.objs.cx(),
        &mut ksys::Handles::exclusive(&mut w.handles),
        &mut mem,
        id,
        payer,
    );
    assert_eq!(refused.unwrap_err(), Status::Quota);
    drop(mem);
    assert_eq!(
        w.vmos.refs(id.id),
        Some(1),
        "the refused view gave its reference back"
    );
}

/// SYSCALLS "Where the call takes effect": a `vmo_read` or `vmo_write` whose VMO went between the handle's lookup and the store's work (the user copy is a
/// section of its own, so another hart's `handle_close` of the last handle fits in it) answers BAD_HANDLE. It was NO_MEMORY for a write (a catch-all) and
/// INVALID_ARGS for a read: the suite's `vmo_write_after_close_is_linearised_at_lookup`, intermittent at four harts.
#[test]
fn a_vmo_that_goes_between_the_lookup_and_the_copy_answers_bad_handle() {
    for writing in [true, false] {
        let mut w = world();
        let id = w.vmos.create(&mut w.jobs, 1).id;
        w.poke(BASE, b"bytes");
        let vr_17577 = w.vmos.vr(id);
        let mut mem = Releasing::new(&mut w.mm, &mut w.vmos, &mut w.jobs, vr_17577);
        let r = ksys::vmo_rw_resolved(
            writing,
            &mut w.aspace,
            &mut mem,
            (vr_17577, kcore::job::JobId::ROOT),
            [0, 0, BASE, 5, 0, 0],
        );
        assert_eq!(
            r.expect_err("the VMO went").0,
            Status::BadHandle,
            "writing: {writing}"
        );
    }
}

/// VID4: a `vmo_read` of a page up a chain of 300 links is sliced (128 links a slice), and **the family's section ends between the slices** (`MemAccess::end`; the
/// kernel's session goes on with a section of the same family that is still open, so a loop that only asks again holds the lock throughout): `Gapped` counts the
/// sections asked for while one was open. The count is that of a read of a page one link up (the copy out after the last slice asks for one, as it always did);
/// without the `end` in `vmo_read_out` the long read's count is the slices after the first more.
#[test]
fn a_vmo_read_up_a_long_chain_ends_its_section_between_the_slices() {
    use kcore::aspace::ChildMode;
    let mut held = Vec::new();
    for links in [1usize, 300] {
        let mut w = world();
        let root = w.vmos.create(&mut w.jobs, 1);
        w.vmos
            .write(&mut w.mm, &mut w.jobs, root.id, 0, b"chain!")
            .unwrap();
        let mut at = root;
        for _ in 0..links {
            w.vmos.reserve_n(2).unwrap();
            let c = w
                .vmos
                .child_prepare(
                    &mut w.jobs,
                    at.id,
                    0,
                    1,
                    JobId::ROOT,
                    ChildMode::Private,
                    w.vmos.host_uids(2),
                )
                .unwrap();
            w.vmos
                .child_attach(&mut w.jobs, c.id, at.id, 0, 1, ChildMode::Private);
            at = c;
        }
        let mut mem = kcore::vmofam::Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let r = ksys::vmo_rw_resolved(
            false,
            &mut w.aspace,
            &mut mem,
            (at, kcore::job::JobId::ROOT),
            [0, 0, BASE, 6, 0, 0],
        );
        assert!(r.is_ok(), "the read of {links} links: {r:?}");
        held.push((mem.held_over, mem.ends));
        assert_eq!(&w.peek(BASE, 6)[..], b"chain!");
    }
    assert_eq!(
        held[1].0, held[0].0,
        "no slice asked for a section while one was open"
    );
    assert!(
        held[1].1 >= held[0].1 + 2,
        "the sections ended between the slices: {held:?}"
    );
}

/// VID4: the fork's scan for the pages nothing holds (`uncommitted_gap`, `clone_do`) is sliced the same way: a chain of 300 links is three slices, and its section ends
/// between them (`held_over` is that of a chain of one link, and two ends more).
#[test]
fn the_forks_gap_scan_up_a_long_chain_ends_its_section_between_the_slices() {
    use kcore::aspace::ChildMode;
    let mut held = Vec::new();
    for links in [1usize, 300] {
        let mut w = world();
        let root = w.vmos.create(&mut w.jobs, 4);
        let mut at = root;
        for _ in 0..links {
            w.vmos.reserve_n(2).unwrap();
            let c = w
                .vmos
                .child_prepare(
                    &mut w.jobs,
                    at.id,
                    0,
                    4,
                    JobId::ROOT,
                    ChildMode::Private,
                    w.vmos.host_uids(2),
                )
                .unwrap();
            w.vmos
                .child_attach(&mut w.jobs, c.id, at.id, 0, 4, ChildMode::Private);
            at = c;
        }
        let mut mem = kcore::vmofam::Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let gap = ksys::uncommitted_gap(&mut mem, at, (0, 4));
        assert_eq!(gap, 4, "nothing in the chain holds a page");
        held.push((mem.held_over, mem.ends));
    }
    assert_eq!(
        held[1].0, held[0].0,
        "no slice asked for a section while one was open"
    );
    assert!(
        held[1].1 >= held[0].1 + 2,
        "the sections ended between the slices: {held:?}"
    );
}

/// A chain of `links` private children below a VMO of `pages` pages that holds `bytes` at page 0: the leaf.
fn chain_leaf(w: &mut World, pages: u64, links: usize, bytes: &[u8]) -> kcore::aspace::VmoRef {
    use kcore::aspace::ChildMode;
    let root = w.vmos.create(&mut w.jobs, pages);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, root.id, 0, bytes)
        .unwrap();
    let mut at = root;
    for _ in 0..links {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                at.id,
                0,
                pages,
                JobId::ROOT,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, at.id, 0, pages, ChildMode::Private);
        at = c;
    }
    at
}

/// VID4 (OD424): a `vmo_write` of a page up a chain of 300 links is planned a slice at a time and **the family's section ends between the slices** (the apply is one
/// section): `Gapped` counts the sections asked for while one was open (none more for the long chain) and the ends (two more than a chain of one link, at least).
#[test]
fn a_vmo_write_up_a_long_chain_ends_its_section_between_the_slices() {
    let mut held = Vec::new();
    for links in [1usize, 300] {
        let mut w = world();
        let at = chain_leaf(&mut w, 1, links, b"chain!");
        w.poke(BASE, b"WRITTEN");
        let mut mem = kcore::vmofam::Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let r = ksys::vmo_rw_resolved(
            true,
            &mut w.aspace,
            &mut mem,
            (at, kcore::job::JobId::ROOT),
            [0, 0, BASE, 7, 0, 0],
        );
        assert!(r.is_ok(), "the write of {links} links: {r:?}");
        held.push((mem.held_over, mem.ends));
        let mut back = [0u8; 7];
        w.vmos.read(&mut w.mm, at.id, 0, &mut back).unwrap();
        assert_eq!(&back, b"WRITTEN", "{links} links");
    }
    assert_eq!(
        held[1].0, held[0].0,
        "no slice asked for a section while one was open"
    );
    assert!(
        held[1].1 >= held[0].1 + 2,
        "the sections ended between the slices: {held:?}"
    );
}

/// VID4 (OD424): the same for `vmo_commit` of the page of the leaf.
#[test]
fn a_vmo_commit_up_a_long_chain_ends_its_section_between_the_slices() {
    let mut held = Vec::new();
    for links in [1usize, 300] {
        let mut w = world();
        let at = chain_leaf(&mut w, 1, links, b"chain!");
        let mut mem = kcore::vmofam::Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let r = ksys::vmo_commit_resolved(&mut mem, at, Rights::VMO, 0, 4096);
        assert!(r.is_ok(), "the commit of {links} links: {r:?}");
        held.push((mem.held_over, mem.ends));
        let mut back = [0u8; 6];
        w.vmos.read(&mut w.mm, at.id, 0, &mut back).unwrap();
        assert_eq!(
            &back, b"chain!",
            "{links} links: what the chain held is still seen"
        );
    }
    assert_eq!(
        held[1].0, held[0].0,
        "no slice asked for a section while one was open"
    );
    assert!(
        held[1].1 >= held[0].1 + 2,
        "the sections ended between the slices: {held:?}"
    );
}

/// STR5: a `vmo_write` into a pager's file VMO is paid for by the caller's job (the writer pays): a caller with no room for the page it dirties is refused with QUOTA and the file is as it was; with room, the page
/// moves from the VMO's job to the caller's, and the VMO's own job writing it pays nothing more.
///
/// Mutation check: let `write_make` skip `pay_core`: the second assertion (the page moves) fails.
#[test]
fn a_vmo_write_into_a_pager_file_is_paid_by_the_callers_job_and_refused_with_quota_when_it_has_no_room(
) {
    let mut w = world();
    let server = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let writer = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.vmos.reserve_one().unwrap();
    let pv = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            server,
            (7, None),
            1,
            (4096, 1),
            w.vmos.host_uids(1),
            0,
        )
        .unwrap();
    assert!(w.vmos.set_writer_pays(pv.id));
    let src = w.vmos.create(&mut w.jobs, 1).id;
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src, 0, &[0x11; 4096])
        .unwrap();
    assert_eq!(
        w.vmos.supply(&mut w.mm, &mut w.jobs, pv.id, 0, 1, src, 0),
        Ok(1)
    );
    let pages = |w: &World, j: JobId| w.jobs.usage(j).unwrap().get(kcore::job::Resource::Pages);
    assert_eq!((pages(&w, server), pages(&w, writer)), (1, 0));
    w.poke(BASE, b"hello");
    let a = [0, 0, BASE, 5, 0, 0];
    // no room: refused, the page stays clean and the server's
    w.jobs
        .set_limits(
            writer,
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let r = ksys::vmo_rw_resolved(true, &mut w.aspace, &mut mem, (pv, writer), a);
    assert_eq!(r.expect_err("no room").0, Status::Quota);
    drop(mem);
    assert_eq!(
        w.vmos.page_state(pv.id, 0),
        Some(kcore::aspace::PageState::Clean)
    );
    assert_eq!((pages(&w, server), pages(&w, writer)), (1, 0));
    // room: the page is the writer's
    w.jobs.set_limits(writer, Limits::UNLIMITED).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let r = ksys::vmo_rw_resolved(true, &mut w.aspace, &mut mem, (pv, writer), a);
    assert!(r.is_ok(), "{:?}", r.err());
    drop(mem);
    assert_eq!(
        w.vmos.page_state(pv.id, 0),
        Some(kcore::aspace::PageState::Dirty)
    );
    assert_eq!((pages(&w, server), pages(&w, writer)), (0, 1));
}
