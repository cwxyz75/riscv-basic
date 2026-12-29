//! What `meta_used` (the figure `max_meta` limits) says against the blocks the tree really holds, priced as the user heap commits them
//! (`nettcp::footprint::block_footprint`, held to `heapcore`'s classes by nettcp's own test): the charge is never below what is held, and
//! not much above it. File data is another limit's (`max_bytes`): every file here is empty.

use memfs::{AttrType, Fs, Limits, NodeId, ROOT};
use nettcp::footprint::block_footprint;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Allocations of this thread left before one is refused (0: none is).
    static FAIL_AT: Cell<usize> = const { Cell::new(0) };
    /// The footprint of the blocks this thread has allocated less that of those it has freed, modulo 2^N: a thread also frees blocks
    /// another made (the harness's, at a test thread's start), so this can be "below zero". Only a difference of two readings
    /// ([`since`]) means anything, and it is taken wrapping.
    static LIVE: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is the system allocator's; only a thread-local counter is added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let refuse = FAIL_AT.try_with(|f| {
            let n = f.get();
            f.set(n.saturating_sub(1));
            n == 1
        });
        if refuse == Ok(true) {
            return std::ptr::null_mut();
        }
        let _ = LIVE.try_with(|b| b.set(b.get().wrapping_add(block_footprint(l.size()))));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let _ = LIVE.try_with(|b| b.set(b.get().wrapping_sub(block_footprint(l.size()))));
        System.dealloc(p, l)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn live() -> usize {
    LIVE.with(Cell::get)
}

/// What has been allocated and not freed since `base = live()` was read. A net free since then is a huge number, which fails every
/// bound a test puts on what is held.
fn since(base: usize) -> usize {
    live().wrapping_sub(base)
}

/// The tree, and what was live before it was made (every temporary of the test is dropped before a look, or made before this).
struct Held {
    fs: Fs,
    base: usize,
}

impl Held {
    fn new() -> Held {
        let base = live();
        let limits = Limits {
            max_nodes: 1 << 20,
            max_meta: 1 << 30,
            ..Limits::default()
        };
        Held {
            fs: Fs::new(limits).unwrap(),
            base,
        }
    }

    fn check(&self, what: &str) {
        let held = since(self.base);
        let said = self.fs.meta_used();
        assert!(
            said >= held,
            "{what}: {said} charged, {held} held ({} nodes)",
            self.fs.node_count()
        );
        // (and close to it: the price is the heap's own, so what differs is the root's vectors and the owners' table)
        assert!(
            self.fs.held_bytes() <= held + 512,
            "{what}: {} counted, {held} held",
            self.fs.held_bytes()
        );
    }
}

fn name(i: u32) -> String {
    format!("n{i:05}")
}

/// The counter starts just "below zero", as a thread's does that has freed a block it did not make (seen on Linux): the measure
/// is the same.
#[test]
fn a_count_that_starts_below_zero_measures_the_same() {
    LIVE.with(|b| b.set(0usize.wrapping_sub(64)));
    let mut h = Held::new();
    h.check("an empty tree");
    h.fs.create_file(ROOT, b"a").unwrap();
    h.check("a create");
}

#[test]
fn files_in_one_directory_are_charged_what_they_hold() {
    let mut h = Held::new();
    h.check("an empty tree");
    for i in 0..1200u32 {
        h.fs.create_file(ROOT, name(i).as_bytes()).unwrap();
        h.check("a create");
    }
    for i in 0..1200u32 {
        if i % 8 != 0 {
            h.fs.unlink(ROOT, name(i).as_bytes()).unwrap();
            h.check("an unlink");
        }
    }
    for i in (0..1200u32).step_by(8) {
        h.fs.unlink(ROOT, name(i).as_bytes()).unwrap();
        h.check("the last unlinks");
    }
}

#[test]
fn the_first_files_of_many_directories_are_charged_what_they_hold() {
    let mut h = Held::new();
    // (the list of them is the test's: it is made before anything is measured against the base)
    let before = live();
    let mut dirs: Vec<NodeId> = Vec::with_capacity(200);
    h.base = h.base.wrapping_add(since(before));
    for i in 0..200u32 {
        let d = h.fs.mkdir(ROOT, name(i).as_bytes()).unwrap();
        dirs.push(d);
        h.check("a mkdir");
        h.fs.create_file(d, b"a").unwrap();
        h.check("a first file");
        h.fs.create_file(d, b"b").unwrap();
        h.check("a second file");
    }
    // moved out of one directory after another, each directory left with what a removal keeps
    for (i, &d) in dirs.iter().enumerate() {
        h.fs.rename(d, b"a", ROOT, format!("moved-{i}").as_bytes())
            .unwrap();
        h.check("a move");
    }
}

#[test]
fn attributes_indexes_links_and_long_names_are_charged_what_they_hold() {
    let mut h = Held::new();
    h.fs.make_index(b"tag", AttrType::Text).unwrap();
    h.check("an index");
    let long = [b'l'; 250];
    h.fs.create_file(ROOT, &long).unwrap();
    h.check("a long name");
    for i in 0..300u32 {
        let f = h.fs.create_file(ROOT, name(i).as_bytes()).unwrap();
        h.fs.attr_set(f, b"tag", AttrType::Text, &[b'v'; 40])
            .unwrap();
        h.check("an indexed attribute");
        h.fs.attr_set(f, format!("own-{i}").as_bytes(), AttrType::U64, &[1; 8])
            .unwrap();
        h.check("an attribute of its own name");
        h.fs.symlink(ROOT, format!("s{i}").as_bytes(), &[b't'; 100], ROOT)
            .unwrap();
        h.check("a symlink");
    }
    h.fs.make_index(b"late", AttrType::Bytes).unwrap();
    for i in 0..300u32 {
        let f = h.fs.lookup(ROOT, name(i).as_bytes()).unwrap();
        h.fs.attr_set(f, b"late", AttrType::Bytes, &[i as u8; 200])
            .unwrap();
        h.check("a late index entry");
        h.fs.attr_set(f, b"tag", AttrType::Text, b"w").unwrap();
        h.check("a replaced value");
        h.fs.rename(
            ROOT,
            name(i).as_bytes(),
            ROOT,
            &[&long[..200], name(i).as_bytes()].concat(),
        )
        .unwrap();
        h.check("a longer name");
    }
    for i in 0..300u32 {
        let n = [&long[..200], name(i).as_bytes()].concat();
        let f = h.fs.lookup(ROOT, &n).unwrap();
        h.fs.attr_remove(f, b"late").unwrap();
        drop(n);
        h.check("an attribute removed");
        h.fs.unlink(ROOT, &[&long[..200], name(i).as_bytes()].concat())
            .unwrap();
        h.check("a node with attributes removed");
    }
}

#[test]
fn the_limit_is_on_what_is_held() {
    let limits = Limits {
        max_nodes: 1 << 20,
        max_meta: 256 * 1024,
        ..Limits::default()
    };
    let base = live();
    let mut fs = Fs::new(limits).unwrap();
    let mut made = 0u32;
    while fs.create_file(ROOT, name(made).as_bytes()).is_ok() {
        made += 1;
    }
    assert!(made > 50, "{made}");
    let held = since(base);
    assert!(
        held <= limits.max_meta + 4096,
        "{held} held of {}",
        limits.max_meta
    );
}

/// Random operations, some with an allocation refused, at a limit that binds and at one that does not: after every step the charge
/// covers what is held, and the limit is not passed by more than a vector's doubling.
#[test]
fn random_operations_with_refusals_stay_charged_and_within_the_limit() {
    for seed in 1..=12u64 {
        let max_meta = if seed % 2 == 0 { 96 * 1024 } else { 1 << 30 };
        let base = live();
        let mut fs = Fs::new(Limits {
            max_nodes: 1 << 20,
            max_meta,
            ..Limits::default()
        })
        .unwrap();
        let mut x = seed;
        let mut r = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for step in 0..1500u32 {
            let what = r(12);
            let (a, b) = (r(60) as u32, r(60) as u32);
            let mut name_a = [b'n'; 120];
            name_a[0] = b'a' + (a % 26) as u8;
            name_a[1] = b'a' + (a / 26) as u8;
            let na = &name_a[..2 + (a as usize % 3) * 59];
            let mut name_b = [b'n'; 120];
            name_b[0] = b'a' + (b % 26) as u8;
            name_b[1] = b'a' + (b / 26) as u8;
            let nb = &name_b[..2 + (b as usize % 3) * 59];
            let attr = [b'k', b'0' + (r(8) as u8)];
            let value = [b'v'; 64];
            let value = &value[..8 + 8 * r(8) as usize];
            let ty = if r(2) == 0 {
                AttrType::Bytes
            } else {
                AttrType::Text
            };
            let target = fs.lookup(ROOT, na).unwrap_or(ROOT);
            FAIL_AT.with(|f| f.set(if r(4) == 0 { 1 + r(5) as usize } else { 0 }));
            match what {
                0 => drop(fs.create_file(ROOT, na)),
                1 => drop(fs.mkdir(ROOT, na)),
                2 => drop(fs.symlink(ROOT, na, value, ROOT)),
                3 => drop(fs.mksock(ROOT, na, 0o600, 1, u64::from(step) + 1, None)),
                4 => drop(fs.unlink(ROOT, na)),
                5 => drop(fs.rename(ROOT, na, ROOT, nb)),
                6 | 7 => drop(fs.attr_set(target, &attr, ty, value)),
                8 => drop(fs.attr_remove(target, &attr)),
                9 => drop(fs.make_index(&attr, ty)),
                10 => drop(fs.retain(target)),
                _ => fs.release(target),
            }
            FAIL_AT.with(|f| f.set(0));
            let held = since(base);
            assert!(
                fs.meta_used() >= held,
                "seed {seed} step {step} op {what}: {} charged, {held} held",
                fs.meta_used()
            );
            assert!(
                held <= max_meta + max_meta / 8,
                "seed {seed} step {step} op {what}: {held} of {max_meta}"
            );
        }
    }
}

/// The back-fill of an index, and a change of an attribute's type under an index, at the limit.
#[test]
fn an_index_is_charged_and_refused_at_the_limit() {
    let max_meta = 256 * 1024;
    let base = live();
    let mut fs = Fs::new(Limits {
        max_nodes: 1 << 20,
        max_meta,
        ..Limits::default()
    })
    .unwrap();
    for i in 0..16u8 {
        fs.make_index(&[b'i', b'a' + i], AttrType::U64).unwrap();
    }
    let mut files = 0u32;
    'fill: while let Ok(f) = fs.create_file(ROOT, name(files).as_bytes()) {
        files += 1;
        for i in 0..16u8 {
            if fs
                .attr_set(f, &[b'i', b'a' + i], AttrType::Bytes, &[1; 8])
                .is_err()
            {
                break 'fill;
            }
        }
    }
    for k in 0..files {
        let f = fs.lookup(ROOT, name(k).as_bytes()).unwrap();
        for i in 0..16u8 {
            let _ = fs.attr_set(f, &[b'i', b'a' + i], AttrType::U64, &[1; 8]);
        }
    }
    let held = since(base);
    assert!(fs.meta_used() >= held);
    assert!(held <= max_meta + max_meta / 8, "{held} of {max_meta}");
    // (an index over values that are already there)
    let _ = fs.make_index(b"ix", AttrType::Bytes);
    let mut fs2 = Fs::new(Limits {
        max_meta: 1 << 30,
        max_nodes: 1 << 20,
        ..Limits::default()
    })
    .unwrap();
    for k in 0..500u32 {
        let f = fs2.create_file(ROOT, name(k).as_bytes()).unwrap();
        fs2.attr_set(f, b"late", AttrType::Bytes, &[7; 40]).unwrap();
    }
    let before = live();
    let said = fs2.meta_used();
    fs2.make_index(b"late", AttrType::Bytes).unwrap();
    assert!(fs2.meta_used() - said >= since(before));
}
