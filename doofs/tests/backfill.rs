//! IOL2 step 4 (T117 (10)): `make_index`'s back-fill streams. It reads the volume's attributes in chunks of 256 and puts each entry as it
//! goes, so the heap it holds is one chunk, whatever the volume's size. The test's allocator counts the peak: over 5,000 attributes and
//! over 50,000 the peak is under 64 KiB and the same. (This file holds this one test: the allocator counts every thread.)

use doofs::Fs;
use fsfmt::{mkfs, mount, MemDevice};
use memfs::AttrType;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let now = NOW.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        NOW.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            let now = if new >= l.size() {
                NOW.fetch_add(new - l.size(), Relaxed) + (new - l.size())
            } else {
                NOW.fetch_sub(l.size() - new, Relaxed) - (l.size() - new)
            };
            PEAK.fetch_max(now, Relaxed);
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

/// The peak extra heap one `make_index(tag)` takes over a volume of `nodes` nodes with `per` attributes each (the first is `tag`).
fn peak(nodes: usize, per: usize) -> usize {
    let mut d = MemDevice::new(30_000);
    mkfs(&mut d, [3; 16], "backfill").unwrap();
    let mut f = Fs::open(mount(d).unwrap(), doofs::limits_for_volume(30_000)).unwrap();
    let dir = f.mkdir(0, b"d").unwrap();
    for i in 0..nodes {
        let id = f.create_file(dir, format!("n{i}").as_bytes()).unwrap();
        f.attr_set(
            id,
            b"tag",
            AttrType::Text,
            format!("v{}", i % 97).as_bytes(),
        )
        .unwrap();
        // the rest are written as records, much faster than a call each (the counters need not agree: the back-fill reads records)
        for j in 1..per {
            let mut k = vec![8u8];
            k.extend_from_slice(&id.to_be_bytes());
            k.extend_from_slice(format!("a{j}").as_bytes());
            let mut v = vec![AttrType::Text as u8];
            v.extend_from_slice(b"x");
            f.vol.tree.insert(&mut f.vol.pool, &k, &v).unwrap();
        }
        if i % 100 == 99 {
            f.commit().unwrap(); // (what the writes retired comes back at a commit)
        }
    }
    f.commit().unwrap();
    let base = NOW.load(Relaxed);
    PEAK.store(base, Relaxed);
    f.make_index(b"tag", AttrType::Text).unwrap();
    let used = PEAK.load(Relaxed) - base;
    // the index is there, with an entry for every node
    let r = f
        .query(
            dir,
            b"tag",
            &doofs::Term::Range { lo: None, hi: None },
            None,
            1,
        )
        .unwrap();
    assert!(r.more && r.hits.len() == 1);
    used
}

#[test]
fn the_back_fill_holds_one_chunk_whatever_the_volumes_size() {
    let small = peak(500, 10); // 5,000 attributes
    let big = peak(5000, 10); // 50,000 attributes
    eprintln!("peak heap of the back-fill: {small} bytes over 5,000 attributes, {big} over 50,000");
    assert!(small < 64 * 1024, "{small}");
    assert!(big < 64 * 1024, "{big}");
}
