//! A full volume: a write that cannot be done leaves nothing half done, deleting still works (the reserve), and the space comes
//! back after a commit.

use doofs::{Fs, FsError, Reservation, RESERVE};
use fsfmt::{check, mkfs, mount, verify_all, MemDevice};
use memfs::{Error, Limits};

fn limits() -> Limits {
    Limits {
        max_nodes: 10_000,
        max_bytes: 1 << 30,
        max_file: 1 << 30,
        max_meta: 1 << 30,
    }
}

fn fs(blocks: u64) -> Fs<MemDevice> {
    let mut d = MemDevice::new(blocks);
    mkfs(&mut d, [9; 16], "space").unwrap();
    Fs::open(mount(d).unwrap(), limits()).unwrap()
}

#[test]
fn a_full_volume_refuses_cleanly_keeps_its_data_and_frees_on_delete() {
    let mut f = fs(300);
    let a = f.create_file(0, b"a").unwrap();
    let b = f.create_file(0, b"b").unwrap();
    let mut off = 0u64;
    let chunk = vec![0xA5u8; 4096];
    let err = loop {
        match f.write(a, off, &chunk) {
            Ok(_) => off += 4096,
            Err(e) => break e,
        }
    };
    assert_eq!(err, FsError::NoSpace);
    assert!(
        off > 100 * 4096,
        "it filled a good part of the volume first: {off}"
    );
    // nothing half done: the size, the counters and the data are those of the last good write
    assert_eq!(f.size(a).unwrap(), off);
    assert_eq!(f.counters().bytes, off);
    assert_eq!(f.read(a, off - 4096, 4096).unwrap(), chunk);
    // another file cannot grow either, and creating one is refused too (ordinary writes do not touch the reserve)
    assert_eq!(f.write(b, 0, &chunk), Err(FsError::NoSpace));
    assert_eq!(f.size(b).unwrap(), 0);
    // use up every block the ordinary paths may still take, then make everything durable: nothing is left to reclaim
    for i in 0..5000u32 {
        if f.create_file(0, format!("pad{i}").as_bytes()).is_err() {
            break;
        }
    }
    f.commit().unwrap();
    // deleting works on the full volume (it runs on the reserve), and then the space is there again
    f.unlink(0, b"a").unwrap();
    assert!(f.write(b, 0, &chunk).is_ok(), "space came back");
    f.commit().unwrap();
    let mut vol = f.into_volume();
    let v = verify_all(&mut vol.pool, vol.last.root, vol.last.gen).unwrap();
    assert!(v.entries > 0);
    let rep = check(&mut vol.into_device()).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
}

#[test]
fn a_failed_operation_leaves_the_tree_as_it_was() {
    let mut f = fs(90);
    let a = f.create_file(0, b"a").unwrap();
    let big = vec![1u8; 4096 * 5];
    let mut n = 0;
    while f.write(a, n, &big).is_ok() {
        n += big.len() as u64;
    }
    // the volume is full of data; creating files now fails part way (inode, entry, counters are several writes)
    let mut refused = 0;
    for i in 0..3000u32 {
        if refused >= 3 {
            break;
        }
        let name = format!("f{i}");
        let (counters, root, free) = (f.counters(), f.vol.tree.root(), f.vol.pool.free_blocks());
        match f.create_file(0, name.as_bytes()) {
            Ok(_) => {}
            Err(FsError::NoSpace) => {
                refused += 1;
                assert_eq!(f.counters(), counters, "counters back");
                assert_eq!(f.vol.tree.root(), root, "root back");
                // (the retry commit may have reclaimed blocks: more free is fine, fewer is a leak)
                assert!(f.vol.pool.free_blocks() >= free, "a block was lost");
                assert_eq!(
                    f.lookup(0, name.as_bytes()),
                    Err(FsError::Fs(Error::NotFound))
                );
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    assert!(refused > 0, "the volume did fill up");
    f.vol.tree.verify(&mut f.vol.pool).unwrap();
    // no block is free twice, and none that is free is reachable
    let mut free = f.vol.pool.free_list().to_vec();
    free.sort_unstable();
    assert!(
        free.windows(2).all(|w| w[0] != w[1]),
        "a block is on the free list twice"
    );
    let gen = f.vol.pool.open_gen;
    let v = verify_all(&mut f.vol.pool, f.vol.tree.root(), gen).unwrap();
    assert!(
        v.reachable.iter().all(|a| free.binary_search(a).is_err()),
        "a reachable block is free"
    );
    f.unlink(0, b"a").unwrap();
    f.commit().unwrap();
    assert_eq!(f.counters().bytes, 0);
    assert_eq!(f.lookup(0, b"a"), Err(FsError::Fs(Error::NotFound)));
    assert!(f.create_file(0, b"again").is_ok());
    assert_eq!(RESERVE, 64);
}

#[test]
fn an_open_unlinked_file_is_reaped_at_the_next_mount() {
    let mut f = fs(200);
    let a = f.create_file(0, b"a").unwrap();
    f.write(a, 0, &vec![7u8; 20_000]).unwrap();
    f.retain(a).unwrap();
    f.unlink(0, b"a").unwrap();
    // still readable through the open handle
    assert_eq!(f.read(a, 19_999, 10).unwrap(), vec![7]);
    assert_eq!(f.counters().nodes, 2);
    f.commit().unwrap();
    // "crash" with the file open: the next mount reaps it and frees its blocks
    let dev = f.into_volume().into_device();
    let mut f = Fs::open(mount(dev).unwrap(), limits()).unwrap();
    assert_eq!(f.counters().nodes, 1);
    assert_eq!(f.counters().bytes, 0);
    assert_eq!(f.kind(a), Err(FsError::Fs(Error::NotFound)));
    f.commit().unwrap();
    let mut vol = f.into_volume();
    let v = verify_all(&mut vol.pool, vol.last.root, vol.last.gen).unwrap();
    assert_eq!(
        v.entries, 4,
        "the root inode, the counters, the next-id record and the next-index record: {v:?}"
    );
}

#[test]
fn the_byte_and_file_limits_are_exact() {
    let l = Limits {
        max_nodes: 100,
        max_bytes: 10_000,
        max_file: 8_000,
        max_meta: 1 << 20,
    };
    let mut d = MemDevice::new(400);
    mkfs(&mut d, [3; 16], "q").unwrap();
    let mut f = Fs::open(mount(d).unwrap(), l).unwrap();
    let (a, b) = (
        f.create_file(0, b"a").unwrap(),
        f.create_file(0, b"b").unwrap(),
    );
    assert_eq!(f.write(a, 0, &vec![1; 8_000]), Ok(8_000));
    assert_eq!(
        f.write(a, 8_000, &[1]),
        Err(FsError::Fs(Error::TooBig)),
        "one past max_file"
    );
    assert_eq!(f.set_size(a, 8_001), Err(FsError::Fs(Error::TooBig)));
    assert_eq!(
        f.write(b, 0, &vec![2; 2_000]),
        Ok(2_000),
        "exactly max_bytes in all"
    );
    assert_eq!(
        f.write(b, 2_000, &[2]),
        Err(FsError::Fs(Error::Quota)),
        "one past max_bytes"
    );
    assert_eq!(f.set_size(b, 2_001), Err(FsError::Fs(Error::Quota)));
    f.set_size(a, 7_999).unwrap();
    assert_eq!(f.write(b, 2_000, &[2]), Ok(1), "a freed byte is usable");
}

/// IOL2 (OD410 (2)): a volume's ceilings are the volume's own space: no count of nodes (it was a million, whatever the size), and data, one
/// file and bookkeeping may each fill the volume (it was 64 MiB of metadata).
#[test]
fn a_volumes_ceilings_come_from_the_volume() {
    let l = doofs::limits_for_volume(1 << 28);
    let bytes = (1usize << 28) * fsfmt::BLOCK;
    assert_eq!(l.max_nodes, usize::MAX);
    assert_eq!((l.max_bytes, l.max_file, l.max_meta), (bytes, bytes, bytes));
    // a small volume has small ceilings, and a huge one does not overflow
    let s = doofs::limits_for_volume(300);
    assert_eq!(
        (s.max_bytes, s.max_meta),
        (300 * fsfmt::BLOCK, 300 * fsfmt::BLOCK)
    );
    let h = doofs::limits_for_volume(u64::MAX);
    assert_eq!(h.max_bytes, usize::MAX / 2);
    // and it serves a filesystem
    let mut d = MemDevice::new(300);
    mkfs(&mut d, [9; 16], "ceil").unwrap();
    let mut f = Fs::open(mount(d).unwrap(), s).unwrap();
    f.create_file(0, b"a").unwrap();
}

// ------------------------------------------------------------------------------------------------------------------------------
// STR10: blocks are reserved before a page goes dirty, so that writeback never meets a full disk (`Fs::reserve_run`, `Fs::write_run`, `fsfmt::tree::meta_blocks`).

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Write the scratch file until the ordinary path says the volume is full, and make that durable: what is left is what was promised and what is kept for deleting.
fn fill_ordinary(f: &mut Fs<MemDevice>, scratch: u64, at: &mut u64) {
    let chunk = vec![0x5Au8; 4096];
    loop {
        match f.write(scratch, *at, &chunk) {
            Ok(_) => *at += 4096,
            Err(FsError::NoSpace) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// A random subset of `n` pages from page `first`: `(offset, bytes)` of each page of it, scattered.
fn scattered(rng: &mut Rng, first: u64, n: u64) -> Vec<(u64, Vec<u8>)> {
    let mut v = vec![];
    for i in 0..n {
        if rng.below(3) != 0 || (i == 0 && n == 1) {
            v.push(((first + i) * 4096, vec![(i as u8) ^ 0x3C; 4096]));
        }
    }
    if v.is_empty() {
        v.push((first * 4096, vec![9u8; 4096]));
    }
    v
}

fn refs(v: &[(u64, Vec<u8>)]) -> Vec<(u64, &[u8])> {
    v.iter().map(|(o, d)| (*o, d.as_slice())).collect()
}

/// The rounds of the model: promise records (one promise, one transaction), the volume filled by ordinary writes, every record written back in another order on the full volume.
fn rounds(f: &mut Fs<MemDevice>, files: &[u64], rng: &mut Rng, rounds: usize, what: &str) -> usize {
    let mut written = 0;
    for round in 0..rounds {
        let name = format!("scratch{round}");
        let scratch = f.create_file(0, name.as_bytes()).unwrap();
        let mut scratch_at = 0u64;
        // 1. promise records, as many as the volume will promise (what a grant does)
        let mut recs: Vec<(u64, u64, u64, Reservation)> = vec![]; // (file, first page, pages, promise)
        loop {
            let (file, first, pages) = (
                files[rng.below(files.len() as u64) as usize],
                rng.below(300),
                1 + rng.below(64),
            );
            match f.reserve_pages(pages) {
                Ok(p) => recs.push((file, first, pages, p)),
                Err(FsError::NoSpace) => break,
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(
            recs.len() >= 2,
            "{what} round {round}: the volume promised {} records",
            recs.len()
        );
        // 2. everything else is taken by ordinary writes: nothing promised may be taken
        fill_ordinary(f, scratch, &mut scratch_at);
        f.commit().unwrap();
        // 3. each record is written in one transaction (a scattered part of its pages), on the full volume: none meets NoSpace and none takes an ordinary block.
        //    What is left of each promise is held until the end of the round, so that no later record can lean on it.
        let mut left = vec![];
        while !recs.is_empty() {
            let (file, first, pages, p) = recs.swap_remove(rng.below(recs.len() as u64) as usize);
            let data = scattered(rng, first, pages);
            match f.write_runs(file, &refs(&data), p) {
                Ok((n, rest)) => {
                    assert_eq!(n, data.len() * 4096);
                    left.push(rest);
                    written += 1;
                }
                Err((e, _)) => panic!(
                    "{what} round {round}: {} pages of {pages} promised met {e:?}",
                    data.len()
                ),
            }
            assert_eq!(
                f.overruns(),
                0,
                "{what} round {round}: a transaction took an ordinary block"
            );
        }
        for r in left {
            f.release_promise(r).unwrap();
        }
        assert_eq!(f.reserved(), 0, "every promise was spent or given back");
        // 4. delete the scratch file and cut one file, so that the next round starts on another shape of tree
        f.unlink(0, name.as_bytes()).unwrap();
        f.commit().unwrap();
        let victim = files[rng.below(files.len() as u64) as usize];
        f.set_size(victim, rng.below(40) * 4096).unwrap();
        f.commit().unwrap();
    }
    written
}

fn finish(f: Fs<MemDevice>) {
    let mut vol = f.into_volume();
    verify_all(&mut vol.pool, vol.last.root, vol.last.gen).unwrap();
    let rep = check(&mut vol.into_device()).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
}

#[test]
fn random_writeback_under_a_full_reservation_never_meets_no_space() {
    for seed in [
        0x9E37_79B9_7F4A_7C15u64,
        0xD1B5_4A32_D192_ED03,
        0x2545_F491_4F6C_DD1D,
    ] {
        let mut rng = Rng(seed);
        let mut f = fs(2400);
        let files: Vec<u64> = (0..8)
            .map(|i| f.create_file(0, format!("f{i}").as_bytes()).unwrap())
            .collect();
        let n = rounds(&mut f, &files, &mut rng, 6, &format!("seed {seed:#x}"));
        assert!(n > 12, "{n} records");
        finish(f);
    }
}

#[test]
fn writeback_meets_no_space_on_no_tree_shape_not_even_full_leaves_and_long_keys() {
    // 255-byte names fill the leaves with a few entries each and make the tree deep (the name index and the directory entries both carry the name)
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let mut f = fs(6000);
    let mut files = vec![];
    for i in 0..220u32 {
        let name = format!("{i:05}-{}", "x".repeat(240));
        files.push(f.create_file(0, name.as_bytes()).unwrap());
    }
    assert!(
        f.vol.tree.depth(&mut f.vol.pool).unwrap() >= 3,
        "the tree is deep"
    );
    f.commit().unwrap();
    let files: Vec<u64> = files.into_iter().step_by(25).collect();
    let n = rounds(&mut f, &files, &mut rng, 4, "adversarial tree");
    assert!(n > 4, "{n} records");
    finish(f);
}

#[test]
fn a_promise_is_spent_by_one_transaction_and_a_spent_one_is_refused() {
    let mut f = fs(1200);
    let a = f.create_file(0, b"a").unwrap();
    let p = f.reserve_pages(64).unwrap();
    let one = f.reserve_pages(1).unwrap();
    // (the reason for the rule: the metadata is a cost of the transaction, so 64 pages priced as one transaction are not 64 transactions of one page)
    assert!(
        p.blocks() < 64 * one.blocks(),
        "{} {}",
        p.blocks(),
        one.blocks()
    );
    f.release_promise(one).unwrap();
    let page = vec![1u8; 4096];
    let (n, spent) = f.write_runs(a, &[(0, &page)], p).unwrap();
    assert_eq!(n, 4096);
    // (what is left is for giving back: used again for another transaction it is refused, whole)
    let (e, spent) = f.write_runs(a, &[(4096, &page)], spent).unwrap_err();
    assert!(matches!(e, FsError::Fs(_)), "{e:?}");
    assert_eq!(f.size(a).unwrap(), 4096);
    f.release_promise(spent).unwrap();
    assert_eq!(f.reserved(), 0);
}

/// A promise dropped with blocks in it leaks them until the next mount: it is counted, and the server prints the count at its end (STR10 review).
#[test]
fn a_promise_that_is_dropped_is_counted_as_leaked() {
    let mut f = fs(4096);
    let before = doofs::leaked_promise_blocks();
    let lost = f.reserve_pages(4).unwrap();
    let blocks = lost.blocks();
    drop(lost);
    assert_eq!(doofs::leaked_promise_blocks() - before, blocks);
}

#[test]
fn a_promise_given_back_twice_is_an_error_and_changes_nothing() {
    let mut f = fs(400);
    let p = f.reserve_pages(8).unwrap();
    let blocks = p.blocks();
    assert_eq!(f.reserved(), blocks);
    f.vol.pool.unreserve_blocks(blocks).unwrap();
    assert_eq!(
        f.vol.pool.unreserve_blocks(blocks),
        Err(fsfmt::pool::PoolError::Promise)
    );
    assert_eq!(f.reserved(), 0);
    assert_eq!(
        f.vol.pool.begin_draw(1),
        Err(fsfmt::pool::PoolError::Promise)
    );
    p.forget(); // (its blocks were drawn from outside it: giving it back would be a double release)
}

#[test]
fn an_ordinary_write_cannot_take_a_promised_block() {
    let mut f = fs(400);
    let a = f.create_file(0, b"a").unwrap();
    let b = f.create_file(0, b"b").unwrap();
    let mut at = 0u64;
    let p = f.reserve_pages(16).unwrap();
    let cost = p.blocks();
    assert_eq!(f.reserved(), cost);
    fill_ordinary(&mut f, b, &mut at);
    let free_after_fill = f.vol.pool.available();
    assert!(
        free_after_fill >= cost,
        "the promised blocks are still there: {free_after_fill} < {cost}"
    );
    let data = vec![7u8; 16 * 4096];
    let (n, rest) = f.write_runs(a, &[(0, &data)], p).unwrap();
    assert_eq!(n, data.len());
    assert!(
        rest.blocks() > 0,
        "the bound is not tight: some of it is left"
    );
    f.release_promise(rest).unwrap();
    assert_eq!(f.reserved(), 0);
    // what was given back can be used by ordinary writes again
    let before = f.vol.pool.available();
    let mut extra = 0;
    while f.write(b, at, &[1u8; 4096]).is_ok() {
        at += 4096;
        extra += 1;
    }
    assert!(extra > 0 && extra <= before, "{extra} blocks of {before}");
    assert_eq!(f.write(b, at, &[1u8; 4096]), Err(FsError::NoSpace));
}

#[test]
fn a_run_that_fails_spends_nothing_and_gives_the_promise_back_whole() {
    let mut f = fs(400);
    let a = f.create_file(0, b"a").unwrap();
    let p = f.reserve_pages(8).unwrap();
    let blocks = p.blocks();
    let (e, p) = f
        .write_runs(a, &[(u64::MAX / 2 / 4096 * 4096, &[1u8; 4096])], p)
        .unwrap_err();
    assert!(matches!(e, FsError::Fs(_)), "{e:?}");
    assert_eq!(p.blocks(), blocks);
    assert_eq!(f.reserved(), blocks);
    f.release_promise(p).unwrap();
    assert_eq!(f.reserved(), 0);
}

#[test]
fn a_promise_is_priced_again_when_it_runs_and_a_tree_that_deepened_is_topped_up_or_refused_whole() {
    // (a promise made when the tree was one level deep, for a tree that has grown since: long names make it deep)
    let mut f = fs(9000);
    let a = f.create_file(0, b"a").unwrap();
    let stale = f.reserve_pages_priced(4, 0).unwrap();
    let priced = stale.blocks();
    let mut i = 0;
    while f.vol.tree.depth(&mut f.vol.pool).unwrap() < 3 {
        f.create_file(0, format!("{i:05}-{}", "y".repeat(240)).as_bytes())
            .unwrap();
        i += 1;
        assert!(i < 3000, "the tree did not deepen");
    }
    let depth = f.vol.tree.depth(&mut f.vol.pool).unwrap();
    let need = doofs::run_cost(4, depth, fsfmt::tree::TXN_GROWTH_LEVELS);
    assert!(
        need > priced,
        "the tree outgrew the price: {need} > {priced}"
    );
    // (with room: topped up from the free blocks, and the run is written)
    let data = vec![5u8; 4 * 4096];
    let (_, rest) = f.write_runs(a, &[(0, &data)], stale).unwrap();
    f.release_promise(rest).unwrap();
    assert_eq!(f.reserved(), 0);
    // (with none: the volume is filled first; the run is refused whole, nothing is written and the promise is intact)
    let b = f.create_file(0, b"b").unwrap();
    let stale = f.reserve_pages_priced(4, 0).unwrap();
    let mut at = 0;
    fill_ordinary(&mut f, b, &mut at);
    let size = f.size(a).unwrap();
    let (e, stale) = f
        .write_runs(a, &[(8 * 4096, &vec![6u8; 4 * 4096])], stale)
        .unwrap_err();
    assert_eq!(e, FsError::NoSpace);
    assert_eq!(f.size(a).unwrap(), size, "nothing was written");
    assert_eq!(stale.blocks(), priced);
    f.release_promise(stale).unwrap();
}

#[test]
fn the_cost_of_a_transaction_grows_with_the_keys_and_the_depth_and_saturates() {
    use fsfmt::tree::meta_blocks;
    for depth in 1..6u64 {
        let mut last = 0;
        for keys in 1..200u64 {
            let m = meta_blocks(keys, depth);
            assert!(m >= last && m >= depth, "keys {keys} depth {depth}: {m}");
            last = m;
        }
        assert!(meta_blocks(10, depth + 1) > meta_blocks(10, depth));
    }
    assert_eq!(
        meta_blocks(u64::MAX, u64::MAX),
        u64::MAX,
        "saturating, never wrapping"
    );
}

#[test]
fn a_transaction_that_takes_more_than_its_share_is_counted() {
    // (the hook the model tests rest on: "no ordinary block was taken" must be able to fail)
    let mut f = fs(400);
    let a = f.create_file(0, b"a").unwrap();
    let p = f.reserve_pages(1).unwrap();
    f.vol.pool.begin_draw(1).unwrap();
    f.write(a, 0, &[1u8; 4 * 4096]).unwrap();
    let left = f.vol.pool.end_draw();
    assert_eq!(left, 0);
    assert!(f.overruns() > 0);
    p.forget(); // (its blocks were drawn from outside it: giving it back would be a double release)
}
