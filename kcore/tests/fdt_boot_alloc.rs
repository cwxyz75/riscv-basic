//! T340: the early boot reads a 4096-hart device tree within the early-boot arena. The arena (`heap::ARENA_BYTES`, 1 MiB) is a bump allocator that never
//! reuses a free, so what counts is the **gross** bytes asked of the allocator, not the peak. The old boot parsed the whole tree five times (about 4 to 5 KiB a
//! hart each time); the new one parses it once without what is under `/cpus` (`parse_boot`) and reads the harts a node at a time (`for_each_cpu`,
//! `cpu_intc_harts`), so its cost does not grow with the hart count.

use kcore::fdt::{self, Props};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

mod common;
use common::Dt;

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static GROSS: Cell<usize> = const { Cell::new(0) };
}
struct Counting;
// SAFETY: forwards to the system allocator; the counters are per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ON.with(Cell::get) {
            GROSS.with(|g| g.set(g.get() + l.size()));
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // (a bump arena's grow is a new block: the whole new size is taken again)
        if ON.with(Cell::get) {
            GROSS.with(|g| g.set(g.get() + n));
        }
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

/// The gross bytes `f` asked the allocator for on this thread.
fn gross<R>(f: impl FnOnce() -> R) -> (R, usize) {
    GROSS.with(|g| g.set(0));
    ON.with(|o| o.set(true));
    let r = f();
    ON.with(|o| o.set(false));
    (r, GROSS.with(Cell::get))
}

/// The arena the early boot has (`heap::ARENA_BYTES`).
const ARENA: usize = 1024 * 1024;
const EXTENSIONS: &str = "i\0m\0a\0f\0d\0c\0b\0v\0h\0zicbom\0zicboz\0zicntr\0zicond\0zihintpause\0zihpm\0svade\0sstc\0ssaia\0svinval\0svpbmt\0zba\0zbb\0zbs\0zkr\0";

/// A machine of `harts` harts like the AIA board: cpus with their interrupt controllers, memory, an IMSIC listing every hart, an APLIC, and a handful of devices.
fn machine(harts: u32) -> Vec<u8> {
    let mut d = Dt::new();
    d.begin("");
    d.u32s("#address-cells", &[2]);
    d.u32s("#size-cells", &[2]);
    d.u32s("interrupt-parent", &[0x10]);
    d.begin("cpus");
    d.u32s("#address-cells", &[1]);
    d.u32s("#size-cells", &[0]);
    d.u32s("timebase-frequency", &[10_000_000]);
    for id in 0..harts {
        d.begin(&format!("cpu@{id}"));
        d.u32s("phandle", &[0x100 + id * 2]);
        d.prop("device_type", b"cpu\0");
        d.u32s("reg", &[id]);
        d.prop("status", b"okay\0");
        d.prop("compatible", b"riscv\0");
        d.prop("riscv,isa", b"rv64imafdcbvh_zicbom_zicboz\0");
        d.prop("riscv,isa-base", b"rv64i\0");
        d.prop("riscv,isa-extensions", EXTENSIONS.as_bytes());
        d.prop("mmu-type", b"riscv,sv57\0");
        d.u32s("riscv,cbom-block-size", &[64]);
        d.u32s("riscv,cboz-block-size", &[64]);
        d.begin("interrupt-controller");
        d.u32s("#interrupt-cells", &[1]);
        d.prop("compatible", b"riscv,cpu-intc\0");
        d.prop("interrupt-controller", &[]);
        d.u32s("phandle", &[0x101 + id * 2]);
        d.end();
        d.end();
    }
    d.begin("cpu-map");
    d.begin("cluster0");
    for id in 0..harts {
        d.begin(&format!("core{id}"));
        d.u32s("cpu", &[0x100 + id * 2]);
        d.end();
    }
    d.end();
    d.end();
    d.end();
    d.begin("memory@80000000");
    d.prop("device_type", b"memory\0");
    d.reg(&[(0x8000_0000, 0x4000_0000)]);
    d.end();
    d.begin("soc");
    d.u32s("#address-cells", &[2]);
    d.u32s("#size-cells", &[2]);
    d.prop("ranges", &[]);
    d.begin("imsic@28000000");
    d.u32s("phandle", &[0x20]);
    let ext: Vec<u32> = (0..harts).flat_map(|i| [0x101 + i * 2, 9]).collect();
    d.u32s("interrupts-extended", &ext);
    d.reg(&[(0x2800_0000, 0x1000 * u64::from(harts))]);
    d.u32s("riscv,num-ids", &[255]);
    d.prop("compatible", b"riscv,imsics\0");
    d.end();
    d.begin("aplic@d000000");
    d.u32s("phandle", &[0x10]);
    d.reg(&[(0xd00_0000, 0x8000)]);
    d.u32s("riscv,num-sources", &[96]);
    d.u32s("msi-parent", &[0x20]);
    d.prop("compatible", b"riscv,aplic\0");
    d.end();
    for i in 0..8u64 {
        d.begin(&format!("virtio_mmio@{:x}", 0x1000_1000 + i * 0x1000));
        d.prop("compatible", b"virtio,mmio\0");
        d.reg(&[(0x1000_1000 + i * 0x1000, 0x1000)]);
        d.u32s("interrupts", &[1 + i as u32, 4]);
        d.end();
    }
    d.end();
    d.end();
    d.finish()
}

/// What the early boot does with the tree before the heap has frames, in the new shape: one `parse_boot`, the readers on its result, and the harts a
/// node at a time. Returns what it found, to compare with the full parse's.
fn early_boot(blob: &[u8]) -> (usize, Option<u64>, usize, usize, bool) {
    let tree = fdt::parse_boot(blob).unwrap();
    let memory = fdt::memory_ranges(&tree).len();
    let hz = fdt::timebase_frequency(&tree);
    let intc = fdt::cpu_intc_harts(blob).unwrap();
    let aia = kcore::aiatree::discover_with(&tree, &intc).map_or(0, |a| a.hart_order.len());
    // entropy::init: does the boot hart list Zkr
    let mut zkr = false;
    fdt::for_each_cpu(blob, |n| {
        if n.cells("reg").last() == Some(&0)
            && kcore::isa::extensions_of(n).iter().any(|e| e == "zkr")
        {
            zkr = true;
        }
    })
    .unwrap();
    (memory, hz, aia, tree.len(), zkr)
}

#[test]
fn a_4096_hart_tree_is_read_by_the_early_boot_in_a_fraction_of_the_arena() {
    let blob = machine(kcore::harts::MAX_HARTS as u32);
    assert!(blob.len() <= fdt::MAX_BOOT_DTB_BYTES);
    // T342: what the boot reads is what `resource_dtb` can hand out (the one number, in `abi`), so raising `MAX_HARTS` cannot outrun the cap again
    assert!(
        blob.len() <= abi::limits::MAX_DTB_BYTES,
        "a MAX_HARTS-hart tree is {} bytes, over the {}-byte cap of resource_dtb",
        blob.len(),
        abi::limits::MAX_DTB_BYTES
    );
    assert_eq!(fdt::MAX_BOOT_DTB_BYTES, abi::limits::MAX_DTB_BYTES);

    // the old shape: the whole tree, parsed (five times: memory map, timebase, entropy, the devices, and the boot code that kept it) does not fit
    let (full, one_parse) = gross(|| fdt::parse(&blob).unwrap());
    assert!(
        one_parse > 4 * ARENA,
        "the fixture is meant to be what overflows the arena: one whole parse took {one_parse} bytes"
    );

    let ((memory, hz, aia, kept, zkr), bytes) = gross(|| early_boot(&blob));
    assert_eq!((memory, hz, aia, zkr), (1, Some(10_000_000), 4096, true));
    assert!(
        bytes < ARENA / 2,
        "the early boot of a 4096-hart tree asked for {bytes} bytes of the {ARENA}-byte arena (the whole tree is {one_parse} bytes a parse)"
    );
    // the nodes kept are the tree's but for its harts
    let outside: Vec<_> = full
        .iter()
        .filter(|n| !n.path.starts_with("/cpus/"))
        .collect();
    assert_eq!(kept, outside.len());

    // the cost does not grow with the harts: a tree of 64 harts costs within a small factor of one of 4096 (the IMSIC's list of harts and the
    // controllers' table are the two things that do grow, at a few bytes a hart)
    let small = machine(64);
    let (_, small_bytes) = gross(|| early_boot(&small));
    assert!(
        bytes < small_bytes + 4096 * 128,
        "{bytes} bytes for 4096 harts, {small_bytes} for 64"
    );
}

#[test]
fn the_early_boot_finds_what_the_whole_parse_finds() {
    for harts in [1u32, 4, 70, 4096] {
        let blob = machine(harts);
        let full = fdt::parse(&blob).unwrap();
        let tree = fdt::parse_boot(&blob).unwrap();
        // parse_boot is parse without what is under /cpus, in the same order
        let want: Vec<_> = full
            .iter()
            .filter(|n| !n.path.starts_with("/cpus/"))
            .cloned()
            .collect();
        assert_eq!(tree, want, "{harts} harts");
        assert_eq!(
            fdt::timebase_frequency(&tree),
            fdt::timebase_frequency(&full)
        );
        // the controllers, and the AIA found with them
        let intc = fdt::cpu_intc_harts(&blob).unwrap();
        assert_eq!(intc, fdt::IntcHarts::from_nodes(&full), "{harts} harts");
        assert_eq!(
            kcore::aiatree::discover_with(&tree, &intc),
            kcore::aiatree::discover(&full),
            "{harts} harts"
        );
        // the harts a node at a time: the same ids, the same verdicts
        let boot = harts / 2;
        assert_eq!(
            kcore::harts::boot_ids_from_blob(&blob, boot).unwrap(),
            kcore::harts::boot_ids(&full, boot),
            "{harts} harts"
        );
        let mut ext = kcore::isa::ExtensionScan::new();
        let mut cache = fdt::CacheScan::new();
        let mut seen = 0;
        fdt::for_each_cpu(&blob, |c| {
            ext.cpu(c);
            cache.cache_cpu(c);
            seen += 1;
        })
        .unwrap();
        // (the cpus' children, such as `interrupt-controller`, are not harts: `for_each_cpu` names the cpus and `cpu-map`'s cluster, which the scans ignore)
        assert_eq!(seen, harts as usize + 1, "the cpus and cpu-map");
        assert_eq!(ext.finish(), kcore::isa::missing_extensions(&full));
        assert_eq!(cache.finish(), fdt::cache_block_sizes(&full));
    }
}

/// A fault on one hart is found by the one-at-a-time scans as the whole-tree ones find it.
#[test]
fn a_hart_that_lacks_something_is_found_the_same_way() {
    let blob = machine(8);
    // hart 5's extension list loses `sstc`: patch the property in place (same length: the name is overwritten by `xxxx`)
    let at = blob
        .windows(5)
        .enumerate()
        .filter(|(_, w)| *w == b"sstc\0")
        .map(|(i, _)| i)
        .nth(5)
        .unwrap();
    let mut bad = blob.clone();
    bad[at..at + 4].copy_from_slice(b"xxxx");
    let full = fdt::parse(&bad).unwrap();
    let mut ext = kcore::isa::ExtensionScan::new();
    fdt::for_each_cpu(&bad, |c| ext.cpu(c)).unwrap();
    let got = ext.finish();
    assert_eq!(got, vec![(5, "sstc")]);
    assert_eq!(got, kcore::isa::missing_extensions(&full));
}

/// A hostile blob never panics the new readers (every truncation and a single-byte corruption at each offset), and they agree with `parse` on whether a tree is readable.
#[test]
fn hostile_blobs_never_panic_the_boot_readers() {
    let blob = machine(3);
    let check = |b: &[u8]| {
        let p = fdt::parse(b).map(|_| ());
        let q = fdt::parse_boot(b).map(|_| ());
        let _ = fdt::cpu_intc_harts(b);
        let _ = fdt::for_each_cpu(b, |_| {});
        // a tree `parse` refuses, `parse_boot` refuses too, unless the fault was inside a skipped node's own limits (a skipped node is still walked: same limits)
        assert_eq!(p.is_ok(), q.is_ok());
    };
    for n in 0..blob.len() {
        check(&blob[..n]);
    }
    for i in (0..blob.len()).step_by(3) {
        for v in [0u8, 1, 2, 3, 9, 0x7f, 0xff] {
            let mut c = blob.clone();
            c[i] = v;
            check(&c);
        }
    }
}

/// The kernel's early boot does not parse the whole tree: no call of `kcore::fdt::parse(` is left in `kernel/src` (the model in `early_boot` above is only as good as this).
#[test]
fn the_kernel_never_parses_the_whole_tree() {
    fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, hits);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let s = std::fs::read_to_string(&p).unwrap();
                for (n, l) in s.lines().enumerate() {
                    let code = l.split("//").next().unwrap();
                    if code.contains("fdt::parse(")
                        || code.contains("fdt::parse)")
                        || code.contains("fdt::parse ")
                    {
                        hits.push(format!("{}:{}", p.display(), n + 1));
                    }
                }
            }
        }
    }
    let mut hits = vec![];
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../kernel/src"),
        &mut hits,
    );
    assert!(
        hits.is_empty(),
        "the kernel parses the whole tree (T340: parse_boot, for_each_cpu): {hits:?}"
    );
}
