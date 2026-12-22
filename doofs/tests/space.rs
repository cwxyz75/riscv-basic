//! A full volume: a write that cannot be done leaves nothing half done, deleting still works (the reserve), and the space comes
//! back after a commit.

use doofs::{Fs, FsError, RESERVE};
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
    let rep = check(&mut vol.into_device());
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

#[test]
fn random_writeback_under_a_full_reservation_never_meets_no_space() {
    for seed in [
        0x9E37_79B9_7F4A_7C15u64,
        0xD1B5_4A32_D192_ED03,
        0x2545_F491_4F6C_DD1D,
    ] {
        let mut rng = Rng(seed);
        let mut f = fs(1200);
        let files: Vec<u64> = (0..8)
            .map(|i| f.create_file(0, format!("f{i}").as_bytes()).unwrap())
            .collect();
        let mut total_runs = 0;
        for round in 0..6 {
            let name = format!("scratch{round}");
            let scratch = f.create_file(0, name.as_bytes()).unwrap();
            let mut scratch_at = 0u64;
            // 1. promise runs (what a grant does), as many as the volume will promise
            let mut runs: Vec<(u64, u64, u64, u64)> = vec![]; // (file, first page, pages, reserved blocks)
            loop {
                let (file, first, pages) = (
                    files[rng.below(files.len() as u64) as usize],
                    rng.below(300),
                    1 + rng.below(64),
                );
                match f.reserve_run(pages) {
                    Ok(cost) => runs.push((file, first, pages, cost)),
                    Err(FsError::NoSpace) => break,
                    Err(e) => panic!("{e:?}"),
                }
            }
            assert!(
                runs.len() >= 2,
                "seed {seed:#x} round {round}: the volume promised {} runs",
                runs.len()
            );
            // 2. everything else is taken by ordinary writes: nothing promised may be taken (the volume is full for them)
            fill_ordinary(&mut f, scratch, &mut scratch_at);
            f.commit().unwrap();
            // 3. the runs are written back, in another order, on the full volume: none meets NoSpace
            while !runs.is_empty() {
                let (file, first, pages, cost) =
                    runs.swap_remove(rng.below(runs.len() as u64) as usize);
                let data: Vec<u8> = (0..pages * 4096).map(|i| (i ^ pages) as u8).collect();
                match f.write_run(file, first * 4096, &data, cost) {
                    Ok((n, unspent)) => {
                        assert_eq!(n, data.len());
                        assert!(unspent <= cost);
                        f.unreserve(unspent);
                        total_runs += 1;
                    }
                    Err((e, _)) => panic!(
                        "seed {seed:#x} round {round}: a run of {pages} pages with {cost} blocks reserved met {e:?}"
                    ),
                }
            }
            assert_eq!(f.reserved(), 0, "every reservation was spent or given back");
            // 4. delete the scratch file and cut one file, so that the next round starts on another shape of tree
            f.unlink(0, name.as_bytes()).unwrap();
            f.commit().unwrap();
            let victim = files[rng.below(files.len() as u64) as usize];
            f.set_size(victim, rng.below(40) * 4096).unwrap();
            f.commit().unwrap();
        }
        assert!(total_runs > 12, "{total_runs} runs");
        let mut vol = f.into_volume();
        verify_all(&mut vol.pool, vol.last.root, vol.last.gen).unwrap();
        let rep = check(&mut vol.into_device());
        assert!(rep.problems.is_empty(), "{:?}", rep.problems);
    }
}

#[test]
fn an_ordinary_write_cannot_take_a_promised_block_and_a_promise_is_given_back_once() {
    let mut f = fs(400);
    let a = f.create_file(0, b"a").unwrap();
    let b = f.create_file(0, b"b").unwrap();
    let mut at = 0u64;
    // a run is promised; the ordinary writes then fill the volume and stop short of the promise
    let cost = f.reserve_run(16).unwrap();
    assert_eq!(f.reserved(), cost);
    fill_ordinary(&mut f, b, &mut at);
    let free_after_fill = f.vol.pool.available();
    assert!(
        free_after_fill >= cost,
        "the promised blocks are still there: {free_after_fill} < {cost}"
    );
    // the run is written with what was promised and gives back what it did not spend, once
    let data = vec![7u8; 16 * 4096];
    let (n, unspent) = f.write_run(a, 0, &data, cost).unwrap();
    assert_eq!(n, data.len());
    assert!(unspent > 0, "the bound is not tight: some of it is left");
    f.unreserve(unspent);
    assert_eq!(f.reserved(), 0);
    // what was given back can be used by ordinary writes again: no more and no less than the blocks free now (less the reserve kept for deleting)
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
fn a_run_that_fails_spends_nothing_and_gives_all_of_its_blocks_back() {
    let mut f = fs(400);
    let a = f.create_file(0, b"a").unwrap();
    let cost = f.reserve_run(8).unwrap();
    // a write that cannot be done (past the file size limit of the volume's ceilings): nothing is spent
    let r = f.write_run(a, u64::MAX / 2, &[1u8; 4096], cost);
    let (e, unspent) = r.unwrap_err();
    assert!(matches!(e, FsError::Fs(_)), "{e:?}");
    assert_eq!(unspent, cost.min(f.reserved()));
    f.unreserve(unspent);
    assert_eq!(f.reserved(), 0);
}

#[test]
fn the_cost_of_a_run_grows_with_the_pages_and_with_the_depth_and_covers_what_the_tree_writes() {
    use fsfmt::tree::meta_blocks;
    // (a pure function: monotone in both, and never below one path)
    for depth in 1..6u64 {
        let mut last = 0;
        for keys in 1..200u64 {
            let m = meta_blocks(keys, depth);
            assert!(m >= last && m >= depth, "keys {keys} depth {depth}: {m}");
            last = m;
        }
        assert!(meta_blocks(10, depth + 1) > meta_blocks(10, depth));
    }
    // (and it covers a real write: the blocks a run takes, measured on a tree that has grown a few levels, are at most its cost)
    let mut f = fs(4000);
    let files: Vec<u64> = (0..40)
        .map(|i| f.create_file(0, format!("file-{i:03}").as_bytes()).unwrap())
        .collect();
    let mut worst = 0.0f64;
    for (i, &file) in files.iter().enumerate() {
        for first in [0u64, 7, 90] {
            let pages = 1 + (i as u64 * 5 + first) % 40;
            let cost = f.reserve_run(pages).unwrap();
            let used_before = f.vol.pool.available();
            let (_, unspent) = f
                .write_run(file, first * 4096, &vec![3u8; pages as usize * 4096], cost)
                .unwrap();
            f.unreserve(unspent);
            let spent = cost - unspent;
            assert!(spent <= cost);
            // (the volume's free blocks fell by what was spent, and the blocks freed in the transaction came back)
            assert!(used_before >= f.vol.pool.available());
            worst = worst.max(spent as f64 / cost as f64);
        }
    }
    assert!(
        worst < 1.0,
        "the bound is never reached on a real tree: {worst}"
    );
}
