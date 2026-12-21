//! The device-tree reader against real QEMU trees (`-machine virt,dumpdtb`), with expectations taken
//! from `dtc` (an independent reader) rather than from this parser, plus hostile-input checks.
use kcore::fdt::{self, FdtError};

const VIRT: &[u8] = include_bytes!("fixtures/virt.dtb");
const AIA: &[u8] = include_bytes!("fixtures/virt-aia.dtb");

#[test]
fn the_default_board_has_a_plic_and_eight_virtio_slots() {
    let nodes = fdt::parse(VIRT).unwrap();
    assert_eq!(nodes.len(), 31, "dtc counts 31 nodes");
    assert_eq!(nodes[0].path, "/");
    let soc = nodes.iter().find(|n| n.path == "/soc").unwrap();
    assert!(soc.is_compatible("simple-bus"));
    assert!(nodes.iter().any(|n| n.is_compatible("riscv,plic0")));
    let slots = fdt::virtio_mmio(&nodes);
    assert_eq!(slots.len(), 8);
    for (k, s) in slots.iter().rev().enumerate() {
        // the tree lists them from the highest address down
        assert_eq!(s.base, 0x1000_1000 + k as u64 * 0x1000, "slot {k}");
        assert_eq!(s.size, 0x1000);
        assert_eq!(s.irq, k as u32 + 1);
    }
    let mem = nodes
        .iter()
        .find(|n| n.path.starts_with("/memory@"))
        .unwrap();
    assert_eq!(mem.reg(), Some((0x8000_0000, 128 * 1024 * 1024)));
    assert!(fdt::has_compatible(VIRT, "riscv,plic0"));
}

#[test]
fn the_aia_board_has_no_plic_but_the_same_slots() {
    let nodes = fdt::parse(AIA).unwrap();
    assert_eq!(nodes.len(), 34, "dtc counts 34 nodes");
    assert!(!nodes.iter().any(|n| n.is_compatible("riscv,plic0")));
    assert!(!fdt::has_compatible(AIA, "riscv,plic0"));
    assert!(nodes.iter().any(|n| n.is_compatible("riscv,aplic")));
    assert_eq!(fdt::virtio_mmio(&nodes).len(), 8);
}

/// OD158 (4), T261 B1: the cache-block sizes the data page publishes come from the harts' nodes. The expectations are what `dtc -I dtb -O dts`
/// prints for the fixtures (`riscv,cbom-block-size = <0x40>` and `riscv,cboz-block-size = <0x40>` on every `cpu@N`). The two refusing trees are
/// `virt-aia-smp4.dtb` through `dtc` with one line changed: `cpu@2` without its `riscv,cbom-block-size`, and `cpu@1` with
/// `riscv,cboz-block-size = <0x80>`.
#[test]
fn cache_block_sizes_come_from_every_hart_and_must_agree() {
    let want = fdt::CacheBlocks { cbom: 64, cboz: 64 };
    for (name, blob) in [
        ("virt", VIRT),
        ("virt-aia", AIA),
        (
            "virt-aia-smp4",
            &include_bytes!("fixtures/virt-aia-smp4.dtb")[..],
        ),
        (
            "virt-rva23s64",
            &include_bytes!("fixtures/virt-rva23s64.dtb")[..],
        ),
    ] {
        let nodes = fdt::parse(blob).unwrap();
        assert_eq!(fdt::cache_block_sizes(&nodes), Ok(want), "{name}");
    }
    let missing = fdt::parse(include_bytes!("fixtures/virt-aia-smp4-cbom-missing.dtb")).unwrap();
    assert_eq!(
        fdt::cache_block_sizes(&missing),
        Err(fdt::CacheBlockError::Missing {
            hart: 2,
            prop: "riscv,cbom-block-size"
        })
    );
    let differs = fdt::parse(include_bytes!("fixtures/virt-aia-smp4-cboz-differs.dtb")).unwrap();
    assert_eq!(
        fdt::cache_block_sizes(&differs),
        Err(fdt::CacheBlockError::Differ {
            hart: 1,
            prop: "riscv,cboz-block-size",
            size: 0x80,
            first: 0x40
        })
    );
    // a tree with no hart at all, and a hart whose size is not a power of two
    let mut nodes = fdt::parse(VIRT).unwrap();
    nodes.retain(|n| !n.path.starts_with("/cpus/cpu@"));
    assert_eq!(
        fdt::cache_block_sizes(&nodes),
        Err(fdt::CacheBlockError::NoHarts)
    );
    let mut nodes = fdt::parse(VIRT).unwrap();
    let cpu = nodes.iter_mut().find(|n| n.path == "/cpus/cpu@0").unwrap();
    for (n, v) in cpu.props.iter_mut() {
        if n == "riscv,cboz-block-size" {
            *v = 48u32.to_be_bytes().to_vec();
        }
    }
    assert_eq!(
        fdt::cache_block_sizes(&nodes),
        Err(fdt::CacheBlockError::Missing {
            hart: 0,
            prop: "riscv,cboz-block-size"
        })
    );
}

#[test]
fn header_errors_are_reported() {
    assert_eq!(fdt::parse(&[]).err(), Some(FdtError::BadHeader));
    assert_eq!(fdt::parse(&VIRT[..20]).err(), Some(FdtError::BadHeader));
    let mut bad = VIRT.to_vec();
    bad[0] ^= 1;
    assert_eq!(fdt::parse(&bad).err(), Some(FdtError::BadHeader));
    let mut short = VIRT.to_vec();
    short.truncate(VIRT.len() - 100);
    assert!(
        fdt::parse(&short).is_err(),
        "the header claims more than there is"
    );
    assert_eq!(fdt::total_size(VIRT), Some(VIRT.len()));
}

#[test]
fn every_truncation_and_corruption_is_an_error_or_a_tree_never_a_panic() {
    for n in 0..VIRT.len() {
        let _ = fdt::parse(&VIRT[..n]);
    }
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..4000 {
        let mut c = VIRT.to_vec();
        for _ in 0..1 + next() % 6 {
            let i = (next() % c.len() as u64) as usize;
            c[i] = next() as u8;
        }
        if let Ok(nodes) = fdt::parse(&c) {
            let _ = fdt::virtio_mmio(&nodes); // whatever came out is safe to use
            for n in &nodes {
                let _ = n.reg();
            }
        }
    }
}

#[test]
fn the_limits_bound_a_hostile_tree() {
    // one more empty node than the limit (which leaves room for 4096 harts, OD279) under the root: refused as too big, not parsed
    let mut st: Vec<u8> = vec![];
    let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
    w(&mut st, 1);
    st.extend([0u8; 4]);
    for _ in 0..=fdt::MAX_NODES {
        w(&mut st, 1);
        st.extend(b"n\0\0\0");
        w(&mut st, 2);
    }
    w(&mut st, 2);
    w(&mut st, 9);
    let mut b = vec![];
    let total = 40 + st.len();
    for x in [
        0xd00d_feedu32,
        total as u32,
        40,
        total as u32,
        0,
        17,
        16,
        0,
        0,
        st.len() as u32,
    ] {
        b.extend(x.to_be_bytes());
    }
    b.extend(&st);
    assert_eq!(fdt::parse(&b).err(), Some(FdtError::TooBig));
}

fn tree(strings: &[u8], structure: &[u8]) -> Vec<u8> {
    let off_struct = 40usize;
    let off_strings = off_struct + structure.len();
    let total = off_strings + strings.len();
    let mut b = vec![];
    for x in [
        0xd00d_feedu32,
        total as u32,
        off_struct as u32,
        off_strings as u32,
        0,
        17,
        16,
        0,
        strings.len() as u32,
        structure.len() as u32,
    ] {
        b.extend(x.to_be_bytes());
    }
    b.extend(structure);
    b.extend(strings);
    b
}

#[test]
fn a_long_name_cannot_multiply_into_a_huge_allocation() {
    // one node with a 100 KiB name and thousands of children: every child's path would copy it
    let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
    let mut st = vec![];
    w(&mut st, 1);
    st.extend([0u8; 4]);
    w(&mut st, 1);
    let name = vec![b'a'; 100_000];
    st.extend(&name);
    st.push(0);
    while !st.len().is_multiple_of(4) {
        st.push(0);
    }
    for _ in 0..3000 {
        w(&mut st, 1);
        st.extend(b"c\0\0\0");
        w(&mut st, 2);
    }
    w(&mut st, 2);
    w(&mut st, 2);
    w(&mut st, 9);
    assert_eq!(fdt::parse(&tree(b"x\0", &st)).err(), Some(FdtError::TooBig));
}

#[test]
fn many_properties_sharing_one_huge_name_are_refused() {
    let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
    let mut strings = vec![b'p'; 100_000];
    strings.push(0);
    let mut st = vec![];
    w(&mut st, 1);
    st.extend([0u8; 4]);
    for _ in 0..10_000 / 64 + 1 {
        w(&mut st, 1);
        st.extend(b"n\0\0\0");
        for _ in 0..64 {
            w(&mut st, 3);
            w(&mut st, 0);
            w(&mut st, 0);
        }
        w(&mut st, 2);
    }
    w(&mut st, 2);
    w(&mut st, 9);
    assert_eq!(
        fdt::parse(&tree(&strings, &st)).err(),
        Some(FdtError::TooBig)
    );
}

// ---- FA3: `kshared::fdt::Fdt`, the cursor that user space reads a tree with, against `parse` (the kernel's collected nodes) over the real trees ----

use kcore::fdt::{Fdt, TreeNode};

const FIXTURES: [&[u8]; 8] = [
    include_bytes!("fixtures/virt.dtb"),
    include_bytes!("fixtures/virt-aia.dtb"),
    include_bytes!("fixtures/virt-aia-iommu.dtb"),
    include_bytes!("fixtures/virt-aia-smp4.dtb"),
    include_bytes!("fixtures/virt-aia-smp4-cbom-missing.dtb"),
    include_bytes!("fixtures/virt-aia-smp4-cboz-differs.dtb"),
    include_bytes!("fixtures/virt-rv64.dtb"),
    include_bytes!("fixtures/virt-rva23s64.dtb"),
];

/// The two readers agree on every node: its path, its cell counts, and its properties in order.
fn same_tree(blob: &[u8]) {
    let owned = fdt::parse(blob).unwrap();
    let tree = Fdt::new(blob).unwrap();
    let seen: Vec<_> = tree.nodes().collect();
    assert_eq!(seen.len(), owned.len());
    for (a, b) in seen.iter().zip(&owned) {
        assert!(a.path_is(&b.path), "{} is {}", a.display_path(), b.path);
        assert_eq!(a.display_path().to_string(), b.path);
        assert_eq!(TreeNode::depth(b), TreeNode::depth(a));
        assert_eq!(
            (a.addr_cells(), a.size_cells()),
            (b.addr_cells, b.size_cells),
            "{}",
            b.path
        );
        let props: Vec<(&str, &[u8])> = a.props().collect();
        let want: Vec<(&str, &[u8])> = b
            .props
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_slice()))
            .collect();
        assert_eq!(props, want, "{}", b.path);
        assert_eq!(a.reg(), b.reg(), "{}", b.path);
        assert_eq!(a.regs().collect::<Vec<_>>(), b.regs(), "{}", b.path);
        assert_eq!(
            TreeNode::cells(a, "compatible").len(),
            b.cells("compatible").len()
        );
        // (`find` by path is the same node)
        assert_eq!(
            tree.find(b.path.as_str()).unwrap().props().count(),
            b.props.len(),
            "{}",
            b.path
        );
    }
    assert!(tree.find("/no/such/node").is_none());
}

#[test]
fn the_cursor_and_the_parse_agree_on_every_real_tree() {
    for blob in FIXTURES {
        same_tree(blob);
    }
}

#[test]
fn the_cursor_finds_what_dtc_says_the_default_board_has() {
    let tree = Fdt::new(VIRT).unwrap();
    assert_eq!(tree.nodes().count(), 31, "dtc counts 31 nodes");
    let soc = tree.find("/soc").unwrap();
    assert!(soc.is_compatible("simple-bus"));
    let mem = tree
        .nodes()
        .find(|n| n.display_path().to_string().starts_with("/memory@"))
        .unwrap();
    assert_eq!(mem.reg(), Some((0x8000_0000, 128 * 1024 * 1024)));
    assert_eq!(
        tree.nodes()
            .filter(|n| n.is_compatible("virtio,mmio"))
            .count(),
        8
    );
    assert!(tree.nodes().next().unwrap().path_is("/"));
}

#[test]
fn the_cursor_refuses_what_the_parse_refuses_and_never_panics() {
    for n in 0..VIRT.len() {
        let a = Fdt::new(&VIRT[..n]).map(|_| ());
        assert_eq!(a, fdt::parse(&VIRT[..n]).map(|_| ()), "truncated to {n}");
    }
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..4000 {
        let mut c = VIRT.to_vec();
        for _ in 0..1 + next() % 6 {
            let i = (next() % c.len() as u64) as usize;
            c[i] = next() as u8;
        }
        let tree = Fdt::new(&c);
        assert_eq!(tree.map(|_| ()), fdt::parse(&c).map(|_| ()));
        if let Ok(tree) = tree {
            // (whatever came out is safe to walk, and ends)
            for n in tree.nodes() {
                let _ = (
                    n.reg(),
                    n.regs().count(),
                    n.props().count(),
                    n.display_path().to_string().len(),
                );
            }
        }
    }
    assert_eq!(Fdt::new(&[]).err(), Some(FdtError::BadHeader));
}

/// A tree that gives a child cell counts of its own, and a property after a child (which the specification does not allow, and the readers tolerate alike).
#[test]
fn child_cell_counts_and_late_properties_read_alike() {
    let mut st: Vec<u8> = vec![];
    let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
    let strings = b"#address-cells\0#size-cells\0reg\0late\0";
    let prop = |st: &mut Vec<u8>, nameoff: u32, value: &[u8]| {
        w(st, 3);
        w(st, value.len() as u32);
        w(st, nameoff);
        st.extend(value);
        while !st.len().is_multiple_of(4) {
            st.push(0);
        }
    };
    let name = |st: &mut Vec<u8>, n: &[u8]| {
        w(st, 1);
        st.extend(n);
        st.push(0);
        while !st.len().is_multiple_of(4) {
            st.push(0);
        }
    };
    name(&mut st, b""); // root
    prop(&mut st, 0, &1u32.to_be_bytes()); // #address-cells = 1
    prop(&mut st, 15, &1u32.to_be_bytes()); // #size-cells = 1
    name(&mut st, b"dev@10");
    prop(&mut st, 27, &[0, 0, 0, 0x10, 0, 0, 0, 0x20]); // reg = <0x10 0x20>
    name(&mut st, b"inner");
    w(&mut st, 2);
    prop(&mut st, 31, &[7]); // a property of dev@10 after its child
    w(&mut st, 2);
    w(&mut st, 2);
    w(&mut st, 9);
    let off_struct = 40usize;
    let off_strings = off_struct + st.len();
    let total = off_strings + strings.len();
    let mut b = vec![];
    for x in [
        0xd00d_feedu32,
        total as u32,
        off_struct as u32,
        off_strings as u32,
        0,
        17,
        16,
        0,
        strings.len() as u32,
        st.len() as u32,
    ] {
        b.extend(x.to_be_bytes());
    }
    b.extend(&st);
    b.extend(strings.iter());
    same_tree(&b);
    let tree = Fdt::new(&b).unwrap();
    let dev = tree.find("/dev@10").unwrap();
    assert_eq!(dev.reg(), Some((0x10, 0x20)), "the parent's cell counts");
    assert_eq!(
        dev.prop("late"),
        Some(&[7u8][..]),
        "a property after a child is still the node's"
    );
    assert_eq!(tree.find("/dev@10/inner").unwrap().props().count(), 0);
}

/// A node name that is empty below the root, or holds a `/`, is refused by every reader (a path of names would not mean one node).
#[test]
fn names_that_are_not_names_are_refused() {
    for bad in [&b""[..], b"a/b"] {
        let mut st: Vec<u8> = vec![];
        let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
        w(&mut st, 1);
        st.extend(b"\0\0\0\0");
        w(&mut st, 1);
        st.extend(bad);
        st.push(0);
        while !st.len().is_multiple_of(4) {
            st.push(0);
        }
        w(&mut st, 2);
        w(&mut st, 2);
        w(&mut st, 9);
        let mut b = vec![];
        for x in [
            0xd00d_feedu32,
            (40 + st.len()) as u32,
            40,
            (40 + st.len()) as u32,
            0,
            17,
            16,
            0,
            0,
            st.len() as u32,
        ] {
            b.extend(x.to_be_bytes());
        }
        b.extend(&st);
        assert_eq!(Fdt::new(&b).err(), Some(FdtError::BadStructure));
        assert_eq!(fdt::parse(&b).err(), Some(FdtError::BadStructure));
    }
}
