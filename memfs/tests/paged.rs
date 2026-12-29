//! The VMO store (T16): quota counting across write, truncate and unlink (OD196, OD197: the owner's whole chunks, as the heap store counts them),
//! what `GetVmo` needs of a file (a VMO that is the file, kept while the file lives), the refusals the kernel can give (a commit the job cannot
//! pay, a shrink under a stranger's mapping) leaving the file as it was, and the pages given back. The fake VMOs enforce the kernel's rules.

mod common;
#[path = "common/owned.rs"]
mod owned;
use owned::Owned;

use common::{check_paged_invariants, paged_fs, paged_fs_with, PagedFs};
use memfs::{Error, Fs, Limits, ROOT, ROOT_OWNER};

const CHUNK: usize = 16 * 1024;

fn pages(n: usize) -> usize {
    n * 4096
}

fn file(fs: &mut PagedFs, name: &[u8]) -> u32 {
    fs.create_file(ROOT, name).unwrap()
}

#[test]
fn a_new_file_holds_no_memory_and_the_first_byte_makes_its_vmo() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    assert_eq!(fs.store().vmos.live(), 0);
    fs.write(f, 0, b"x").unwrap();
    assert_eq!(fs.store().vmos.live(), 1);
    assert_eq!(fs.store().vmos.committed_pages(), 1);
    assert_eq!(fs.read_v(f, 0, 10), Ok(b"x".to_vec()));
    check_paged_invariants(&fs, "one byte");
}

#[test]
fn quota_counts_whole_chunks_across_write_truncate_and_unlink() {
    let mut fs = paged_fs();
    fs.set_held_limit(10 * CHUNK);
    let f = file(&mut fs, b"f");
    // one byte holds a chunk, as for the heap store
    fs.write(f, 0, b"x").unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER), Some((CHUNK, 10 * CHUNK)));
    // across the chunk boundary
    fs.write(f, 0, &vec![1u8; CHUNK + 1]).unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 2 * CHUNK);
    assert_eq!(fs.store().vmos.committed_pages(), CHUNK / 4096 + 1);
    // truncate gives the chunks back
    fs.set_size(f, 10).unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, CHUNK);
    assert_eq!(fs.store().vmos.committed_pages(), 1);
    fs.set_size(f, 0).unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    assert_eq!(
        fs.store().vmos.live(),
        0,
        "an emptied file nobody was given a handle to holds no VMO"
    );
    // a hole counts, and is zeros
    fs.write(f, 5 * CHUNK as u64, b"end").unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 6 * CHUNK);
    assert!(fs.read_v(f, 0, 5 * CHUNK).unwrap().iter().all(|&b| b == 0));
    // a refused write past the limit changes nothing
    let g = file(&mut fs, b"g");
    let before = fs.store().vmos.committed_pages();
    assert_eq!(fs.write(g, 0, &vec![1u8; 5 * CHUNK]), Err(Error::Quota));
    assert_eq!(fs.size(g), Ok(0));
    assert_eq!(fs.store().vmos.committed_pages(), before);
    // unlink frees it all (nothing holds the node)
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    assert_eq!(fs.store().vmos.live(), 0);
    assert_eq!(fs.store().vmos.committed_pages(), 0);
    check_paged_invariants(&fs, "after unlink");
}

#[test]
fn an_unlinked_file_keeps_its_vmo_while_a_connection_holds_it() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.retain(f).unwrap();
    fs.write(f, 0, b"data").unwrap();
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.store().vmos.live(), 1, "the open file is still its VMO");
    assert_eq!(fs.read_v(f, 0, 4), Ok(b"data".to_vec()));
    fs.release(f);
    assert_eq!(fs.store().vmos.live(), 0);
}

#[test]
fn a_shared_file_keeps_its_vmo_through_truncation_and_has_a_page_to_map() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    // an empty file's VMO holds no page, but the file is charged a chunk once a handle is out (a client cannot hold an object per empty file for free)
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    let h = fs
        .share_file(f, |st, file, len| st.share(file, len).copied())
        .unwrap();
    assert_eq!(fs.store().vmos.committed_pages(), 0);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, CHUNK);
    fs.write(f, 0, &vec![9u8; 3 * 4096 + 5]).unwrap();
    assert_eq!(
        fs.owner_usage(ROOT_OWNER).unwrap().0,
        CHUNK,
        "the chunk it held anyway"
    );
    // the VMO the client holds is the file
    let mut seen = [0u8; 8];
    use memfs::Vmos;
    fs.store().vmos.read(&h, 3 * 4096, &mut seen).unwrap();
    assert_eq!(&seen, &[9, 9, 9, 9, 9, 0, 0, 0]);
    fs.store_mut().vmos.write(&h, 0, b"mapped").unwrap();
    assert_eq!(
        fs.read_v(f, 0, 6),
        Ok(b"mapped".to_vec()),
        "a store through the mapping is a read"
    );
    // truncated to nothing, it is still that VMO (the client's mapping stays the file)
    fs.set_size(f, 0).unwrap();
    assert_eq!(fs.store().vmos.live(), 1);
    assert_eq!(
        fs.store().vmos.committed_pages(),
        0,
        "an empty shared file holds no page"
    );
    assert_eq!(
        fs.owner_usage(ROOT_OWNER).unwrap().0,
        CHUNK,
        "and is still charged a chunk"
    );
    check_paged_invariants(&fs, "shared and empty");
    fs.write(f, 0, b"again").unwrap();
    let mut back = [0u8; 8];
    fs.store().vmos.read(&h, 0, &mut back).unwrap();
    assert_eq!(&back, b"again\0\0\0", "the old bytes did not come back");
    // a second share answers with the same VMO
    let again = fs
        .share_file(f, |st, file, len| st.share(file, len).copied())
        .unwrap();
    assert_eq!(again, h);
    assert_eq!(fs.store().vmos.live(), 1);
    check_paged_invariants(&fs, "shared again");
    // the file goes, the VMO with it
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.store().vmos.live(), 0);
    assert_eq!(
        fs.owner_usage(ROOT_OWNER).unwrap().0,
        0,
        "the charge goes with the file"
    );
}

#[test]
fn sharing_empty_files_is_charged_so_it_cannot_be_free() {
    let mut fs = paged_fs();
    fs.set_held_limit(2 * CHUNK);
    let (a, b, c) = (
        file(&mut fs, b"a"),
        file(&mut fs, b"b"),
        file(&mut fs, b"c"),
    );
    for f in [a, b] {
        fs.share_file(f, |st, file, len| st.share(file, len).copied())
            .unwrap();
    }
    assert_eq!(
        fs.share_file(c, |st, file, len| st.share(file, len).copied()),
        Err(Error::Quota)
    );
    assert_eq!(fs.store().vmos.live(), 2, "a refused share made nothing");
    // a second share of the same file costs nothing more
    fs.share_file(a, |st, file, len| st.share(file, len).copied())
        .unwrap();
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 2 * CHUNK);
}

#[test]
fn growing_a_file_clears_what_a_mapping_stored_past_its_end() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.write(f, 0, b"abc").unwrap();
    let h = fs
        .share_file(f, |st, file, len| st.share(file, len).copied())
        .unwrap();
    use memfs::Vmos;
    // a store through a mapping, past the end of the file but inside its page
    fs.store_mut().vmos.write(&h, 100, b"stale").unwrap();
    fs.set_size(f, 200).unwrap();
    assert!(fs.read_v(f, 3, 200).unwrap().iter().all(|&b| b == 0));
    fs.store_mut().vmos.write(&h, 300, b"stale").unwrap();
    fs.write(f, 400, b"x").unwrap();
    assert!(fs.read_v(f, 200, 200).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn a_directory_has_no_vmo() {
    let mut fs = paged_fs();
    let d = fs.mkdir(ROOT, b"d").unwrap();
    assert!(matches!(
        fs.share_file(d, |_, _, _| Ok(())),
        Err(Error::IsDirectory)
    ));
}

#[test]
fn a_commit_the_job_cannot_pay_changes_nothing() {
    // room for three pages
    let mut fs = paged_fs_with(Limits::default(), 3);
    let f = file(&mut fs, b"f");
    assert_eq!(fs.write(f, 0, &vec![1u8; pages(4)]), Err(Error::NoMemory)); // (the job's quota is the store's refusal, OD409 (7))
    assert_eq!(fs.size(f), Ok(0));
    assert_eq!(
        fs.store().vmos.live(),
        0,
        "the VMO that was made for it is gone again"
    );
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    fs.write(f, 0, &vec![2u8; pages(2)]).unwrap();
    // a growth of an existing file: the VMO is as large as it was
    assert_eq!(fs.set_size(f, pages(5) as u64), Err(Error::NoMemory));
    assert_eq!(fs.size(f), Ok(pages(2) as u64));
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, CHUNK);
    check_paged_invariants(&fs, "after refusals");
    fs.set_size(f, pages(3) as u64).unwrap();
    assert_eq!(fs.store().vmos.committed_pages(), 3);
    // and the pages that were given back can be paid for again
    fs.set_size(f, 0).unwrap();
    assert_eq!(fs.store().vmos.committed_pages(), 0);
}

#[test]
fn a_truncate_is_one_cut_of_the_content_size_and_is_never_refused() {
    // STR24: the store cuts with `set_content_size` alone: the VMO keeps its size, the pages past the end go (the kernel's rule, whatever maps the file), nothing is refused
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.write(f, 0, &vec![7u8; pages(3)]).unwrap();
    let before = fs
        .store()
        .vmos
        .vmos
        .iter()
        .flatten()
        .map(|v| v.size)
        .max()
        .unwrap();
    fs.set_size(f, 10).unwrap();
    assert_eq!(fs.size(f), Ok(10));
    assert_eq!(fs.store().vmos.committed_pages(), 1);
    let after = fs
        .store()
        .vmos
        .vmos
        .iter()
        .flatten()
        .map(|v| v.size)
        .max()
        .unwrap();
    assert_eq!(after, before, "the VMO's size in pages does not move");
    check_paged_invariants(&fs, "after the cut");
    // a growth afterwards reads zeros over everything cut, in the last page too
    fs.set_size(f, pages(4) as u64).unwrap();
    let all = fs.read_v(f, 0, pages(4)).unwrap();
    assert!(all[..10].iter().all(|&b| b == 7));
    assert!(all[10..].iter().all(|&b| b == 0));
    check_paged_invariants(&fs, "after the growth");
}

#[test]
fn a_shrink_inside_the_last_page_zeroes_what_it_leaves_behind() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.write(f, 0, &vec![0xAAu8; 4096]).unwrap();
    fs.set_size(f, 100).unwrap();
    fs.set_size(f, 4096).unwrap();
    let all = fs.read_v(f, 0, 4096).unwrap();
    assert!(all[..100].iter().all(|&b| b == 0xAA));
    assert!(
        all[100..].iter().all(|&b| b == 0),
        "no stale byte after truncate and grow"
    );
}

#[test]
fn the_vmo_store_and_the_heap_store_count_alike() {
    // the same writes and truncations leave the same usage, whichever store holds the bytes
    let mut a: Fs = Fs::new(Limits::default()).unwrap();
    let mut b = paged_fs();
    let (fa, fb) = (
        a.create_file(ROOT, b"f").unwrap(),
        b.create_file(ROOT, b"f").unwrap(),
    );
    for (off, n) in [(0u64, 1usize), (20_000, 7), (100, 90_000), (3, 3)] {
        let data = vec![5u8; n];
        assert_eq!(a.write(fa, off, &data), b.write(fb, off, &data));
        assert_eq!(a.owner_usage(ROOT_OWNER), b.owner_usage(ROOT_OWNER));
        assert_eq!(a.bytes_used(), b.bytes_used());
    }
    for size in [50_000u64, 1, 70_000, 0] {
        assert_eq!(a.set_size(fa, size), b.set_size(fb, size));
        assert_eq!(a.owner_usage(ROOT_OWNER), b.owner_usage(ROOT_OWNER));
        assert_eq!(a.read_v(fa, 0, 100_000), b.read_v(fb, 0, 100_000));
    }
}

#[test]
fn a_file_whose_vmo_has_a_child_still_grows_when_the_vmo_is_larger_than_it_needs() {
    // T326: a shrink of the VMO is refused while a child of it exists, so an emptied shared file keeps a VMO of its old size; a later small growth
    // must not try to shrink it
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.write(f, 0, &vec![4u8; pages(3)]).unwrap();
    fs.share_file(f, |st, file, len| st.share(file, len).copied())
        .unwrap();
    fs.store_mut().vmos.has_child = true;
    fs.set_size(f, 0).unwrap();
    fs.write(f, 0, &vec![6u8; pages(1)]).unwrap();
    assert_eq!(fs.read_v(f, 0, pages(1)), Ok(vec![6u8; pages(1)]));
    fs.write(f, pages(1) as u64, b"x").unwrap();
    fs.set_size(f, pages(5) as u64).unwrap();
    check_paged_invariants(&fs, "grown under a child");
}

#[test]
fn a_streamed_file_has_its_vmo_from_the_open_and_its_content_size_follows_the_length() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    // an open makes the VMO of an empty file, charges nothing (a stream pins no chunk) and names the pager's key
    fs.open_file(f, |st, file, len| st.open_stream(file, len, 77).map(|_| ()))
        .unwrap();
    assert_eq!(fs.store().vmos.live(), 1);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    let content = |fs: &PagedFs| {
        let mut r = None;
        fs.for_each_file(|_, _, f| {
            r = fs
                .store()
                .vmo(f)
                .map(|h| fs.store().vmos.vmos[*h].as_ref().unwrap().content)
        });
        r
    };
    assert_eq!(content(&fs), Some(0));
    // a second open of the same file is the same VMO, attached once
    fs.open_file(f, |st, file, len| st.open_stream(file, len, 77).map(|_| ()))
        .unwrap();
    assert_eq!(fs.store().vmos.live(), 1);
    fs.set_size(f, 5000).unwrap();
    assert_eq!(content(&fs), Some(5000));
    fs.set_size(f, 10).unwrap();
    assert_eq!(content(&fs), Some(10));
    fs.set_size(f, 0).unwrap();
    assert_eq!(content(&fs), Some(0));
    assert_eq!(
        fs.store().vmos.live(),
        1,
        "a streamed empty file keeps its VMO"
    );
    // a cut moves the content size with the length, whatever maps the file (STR24)
    fs.set_size(f, 3 * 4096).unwrap();
    fs.set_size(f, 4096).unwrap();
    assert_eq!(content(&fs), Some(4096));
    check_paged_invariants(&fs, "streamed");
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.store().vmos.live(), 0);
}

/// STR15 (a review finding): a claim that fails after the grants were attached (the kernel refuses the maker or the bind) leaves the file openable. The grants are attached once, the claim is made again at the
/// next open and then once only, and the failure of a VMO the open itself made closes it and leaves nothing for the retry to trip over.
#[test]
fn a_failed_claim_is_retried_at_the_next_open_with_the_grants_attached_once() {
    let mut fs = paged_fs();
    // (a file that has a VMO already, as a `share` makes it: the open keeps it on a failure, so the retry meets what the failure left)
    let f = file(&mut fs, b"f");
    fs.write(f, 0, b"hello").unwrap();
    fs.share_file(f, |st, file, len| st.share(file, len).copied())
        .unwrap();
    let before = fs.store().vmos.live();
    fs.store_mut().vmos.fail_claims = 1;
    let open = |fs: &mut PagedFs| {
        fs.open_file(f, |st, file, len| st.open_stream(file, len, 77).map(|_| ()))
    };
    assert!(open(&mut fs).is_err(), "the claim is refused");
    assert_eq!(fs.store().vmos.live(), before, "the file keeps its VMO");
    assert_eq!(fs.store().vmos.claims, 1);
    // the retry: the grants are not attached again (the fake panics on a second attach), the claim is made and holds
    open(&mut fs).unwrap();
    assert_eq!(fs.store().vmos.claims, 2);
    let mut claimed = 0;
    fs.for_each_file(|_, _, file| {
        let h = fs.store().vmo(file).unwrap();
        claimed += usize::from(fs.store().vmos.vmos[*h].as_ref().unwrap().maker);
    });
    assert_eq!(claimed, 1, "one maker");
    // streamed: a third open claims nothing more
    open(&mut fs).unwrap();
    assert_eq!(fs.store().vmos.claims, 2);

    // a file whose VMO the open makes: a refusal closes it, and the retry makes a new one and attaches its grants afresh
    let g = file(&mut fs, b"g");
    let live = fs.store().vmos.live();
    fs.store_mut().vmos.fail_claims = 1;
    let open_g = |fs: &mut PagedFs| {
        fs.open_file(g, |st, file, len| st.open_stream(file, len, 78).map(|_| ()))
    };
    assert!(open_g(&mut fs).is_err());
    assert_eq!(
        fs.store().vmos.live(),
        live,
        "the VMO the open made is closed"
    );
    open_g(&mut fs).unwrap();
    assert_eq!(fs.store().vmos.live(), live + 1);
    check_paged_invariants(&fs, "retried claim");
}

/// STR18: a file only messages and mappings have touched has its content size equal to its length all along (a file written past its first page by WRITE messages, then opened for a stream, reads every byte),
/// and a growth reads zeros from the old end whatever a client stored in the last page through a mapping (the kernel's, for every file: the store no longer clears it itself).
#[test]
fn a_file_grown_by_messages_has_its_content_size_from_its_creation_and_then_streams_whole() {
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    // (written past its first page by messages: the VMO is made by the first growth, at the length the file had, and the growth says the new one)
    fs.write(f, 0, &vec![7u8; 6000]).unwrap();
    fs.write(f, 6000, &vec![8u8; 3000]).unwrap();
    check_paged_invariants(&fs, "written by messages");
    fs.open_file(f, |st, file, len| st.open_stream(file, len, 5).map(|_| ()))
        .unwrap();
    let mut seen = None;
    fs.for_each_file(|_, len, f| {
        seen = fs
            .store()
            .vmo(f)
            .map(|h| (fs.store().vmos.vmos[*h].as_ref().unwrap().content, len));
    });
    assert_eq!(
        seen,
        Some((9000, 9000)),
        "a stream reads every byte of the file"
    );
    check_paged_invariants(&fs, "opened");
    // (a client stored through a mapping past the end of the file, in its last page: a growth shows zeros there)
    let h = {
        let mut h = 0;
        fs.for_each_file(|_, _, f| h = *fs.store().vmo(f).unwrap());
        h
    };
    fs.store_mut().vmos.vmos[h].as_mut().unwrap().pages[2]
        .as_mut()
        .unwrap()[900] = 0xee;
    fs.set_size(f, 9500).unwrap();
    check_paged_invariants(&fs, "grown over a stored byte");
}

/// STR17: a file's lenders are kept in its own record: made at the first open of their kind, counted by the connections, closed when the last count goes, and
/// whatever a node still keeps goes with it. `made` is what the account is charged for until the file's next NO_HOLDERS.
#[test]
fn a_files_lenders_are_counted_closed_at_zero_and_discarded_with_the_node() {
    use memfs::Vmos;
    let mut fs = paged_fs();
    let f = file(&mut fs, b"f");
    fs.open_file(f, |st, file, len| st.open_stream(file, len, 77).map(|_| ()))
        .unwrap();
    // (the fake's handles stand for the Files the server makes: one more of its objects each)
    let make = |fs: &mut PagedFs| fs.store_mut().vmos.create(4096, 0).unwrap();
    let (r, w) = (make(&mut fs), make(&mut fs));
    assert_eq!(fs.store().vmos.live(), 3);
    {
        let l = fs.file_record_mut(f).unwrap().lenders_mut();
        assert!(!l.any());
        l.put(false, r);
        l.lend(false);
        l.lend(false);
        l.put(true, w);
        l.lend(true);
        assert_eq!((l.count(false), l.count(true), l.made()), (2, 1, 2));
        assert_eq!(l.handle(false), Some(&r));
        // a count that falls but not to 0 keeps the lender
        assert_eq!(l.unlend(false), None);
        assert_eq!(l.handle(false), Some(&r));
        // the last gives the handle back for the server to close, and the lender is gone
        assert_eq!(l.unlend(false), Some(r));
        assert_eq!(l.handle(false), None);
        assert_eq!(
            (l.count(false), l.made()),
            (0, 2),
            "made counts until the reset"
        );
        l.reset_made();
        assert_eq!(l.made(), 0);
        // a lender made and never counted is taken back whole
        let r2 = 99;
        l.put(false, r2);
        assert_eq!(l.made(), 1);
        assert_eq!(l.drop_unused(false), Some(r2));
        assert_eq!(l.made(), 0);
        // one that has a connection is not
        assert_eq!(l.drop_unused(true), None);
    }
    fs.store_mut().vmos.close(r);
    // the node goes with the lender it still keeps: nothing is leaked
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.store().vmos.live(), 0);
}
