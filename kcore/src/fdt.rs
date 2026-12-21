//! The kernel's view of the device tree (S6a-2, S6c). The reader that allocates nothing (the header scans, `walk`, the limits, and `Fdt`, a cursor over the
//! nodes that borrows the blob) is `kshared::fdt`, which user space links too (FA3); it is re-exported here at its old path. What stays here is what builds
//! and keeps the tree on the kernel's heap: [`Node`], an owned node, and [`parse`], which collects the nodes into a `Vec` for the callers that keep one, and
//! the readers of what the boot needs from it (harts, interrupt controllers, cache blocks, virtio slots).
//! Hostile input never panics and costs a bounded amount: every offset is bounds-checked, and the limits cap nodes, depth, properties, name lengths and the
//! bytes the parse retains.

pub use kshared::fdt::{
    be32, bootarg_present, chosen_prop_at, chosen_seeds, console_base, disabled, first_reg_of,
    has_compatible, inherited, phandle, physical, test_finisher_base, walk, Cells, ChosenSeeds,
    Event, Fdt, FdtError, Regs, Tree, TreeNode, MAGIC, MAX_BOOT_DTB_BYTES, MAX_DEPTH, MAX_NAME,
    MAX_NODES, MAX_PROPS_PER_NODE,
};

/// Most bytes the parse may retain in all (paths, property names and values together).
pub const MAX_RETAINED: usize = 8 * 1024 * 1024;

// ---- the whole tree (S6c) ----

use alloc::string::String;
use alloc::vec::Vec;

/// One node: its full path (`/soc/virtio_mmio@10001000`), its properties, and the cell counts its
/// own `reg` is written in (the parent's `#address-cells` and `#size-cells`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub path: String,
    pub props: Vec<(String, Vec<u8>)>,
    pub addr_cells: u32,
    pub size_cells: u32,
}

impl Node {
    pub fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    }

    pub fn u32_prop(&self, name: &str) -> Option<u32> {
        TreeNode::u32_prop(self, name)
    }

    /// Does `compatible` list `name`?
    pub fn is_compatible(&self, name: &str) -> bool {
        TreeNode::is_compatible(self, name)
    }

    /// The first `(address, size)` of `reg`, decoded with the parent's cell counts.
    pub fn reg(&self) -> Option<(u64, u64)> {
        TreeNode::reg(self)
    }
}

impl TreeNode for Node {
    fn depth(&self) -> usize {
        if self.path == "/" {
            0
        } else {
            self.path.matches('/').count()
        }
    }
    fn name(&self, i: usize) -> Option<&str> {
        if i >= self.depth() {
            return None;
        }
        self.path.strip_prefix('/')?.split('/').nth(i)
    }
    fn prop(&self, name: &str) -> Option<&[u8]> {
        Node::prop(self, name)
    }
    fn addr_cells(&self) -> u32 {
        self.addr_cells
    }
    fn size_cells(&self) -> u32 {
        self.size_cells
    }
}

/// The nodes of a parsed tree as a [`Tree`] (what `kshared`'s readers of the IOMMU and of interrupt inheritance take).
#[derive(Debug, Clone, Copy)]
pub struct Nodes<'a>(pub &'a [Node]);

impl Tree for Nodes<'_> {
    type Node<'t>
        = &'t Node
    where
        Self: 't;
    type Nodes<'t>
        = core::slice::Iter<'t, Node>
    where
        Self: 't;

    fn nodes(&self) -> Self::Nodes<'_> {
        self.0.iter()
    }
}

impl Node {
    /// A property read as big-endian 32-bit cells (empty if absent; a trailing partial cell is dropped).
    pub fn cells(&self, name: &str) -> Vec<u32> {
        TreeNode::cells(self, name).iter().collect()
    }

    /// Every `(address, size)` pair of `reg`, decoded with the parent's cell counts (a node with several ranges, like a machine with two
    /// banks of RAM, lists them all). Empty if there is no `reg` or the cell counts are unusable.
    pub fn regs(&self) -> Vec<(u64, u64)> {
        TreeNode::regs(self).collect()
    }
}

/// The RAM the tree describes: every `reg` range of a node whose `device_type` is `memory`.
pub fn memory_ranges(nodes: &[Node]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for n in nodes {
        let is_memory = n
            .prop("device_type")
            .is_some_and(|v| v.split(|&b| b == 0).next() == Some(b"memory"));
        if is_memory {
            out.extend(n.regs());
        }
    }
    out
}

/// The ranges `/reserved-memory` reserves: every `reg` range of a child of that node (firmware, a framebuffer, a ramdisk). A child with
/// no `reg` (a dynamic allocation request) reserves nothing the kernel can name.
pub fn reserved_ranges(nodes: &[Node]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for n in nodes {
        if n.path.starts_with("/reserved-memory/") {
            out.extend(n.regs());
        }
    }
    out
}

/// The memory reservation block of the header: `(address, size)` pairs the loader wants kept (the tree's own copy, OpenSBI's region on some
/// firmware), up to the all-zero terminator. Bounded and bounds-checked like the rest of the reader.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get` is checked; `at` advances by 16 inside the blob; the count is capped
pub fn reservation_block(blob: &[u8]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    if be32(blob, 0) != Some(MAGIC) {
        return out;
    }
    let Some(mut at) = be32(blob, 16).map(|o| o as usize) else {
        return out;
    };
    let be64 = |at: usize| -> Option<u64> {
        Some(u64::from_be_bytes(blob.get(at..at + 8)?.try_into().ok()?))
    };
    while out.len() < 64 {
        let (Some(a), Some(s)) = (be64(at), be64(at + 8)) else {
            break;
        };
        if a == 0 && s == 0 {
            break;
        }
        out.push((a, s));
        at += 16;
    }
    out
}

/// `/cpus/timebase-frequency`: the rate of the `time` counter in hertz (one cell, or two for a very fast counter).
pub fn timebase_frequency(nodes: &[Node]) -> Option<u64> {
    let v = nodes
        .iter()
        .find(|n| n.path == "/cpus")?
        .prop("timebase-frequency")?;
    match v.len() {
        4 => Some(u64::from(u32::from_be_bytes(v.try_into().ok()?))),
        8 => Some(u64::from_be_bytes(v.try_into().ok()?)),
        _ => None,
    }
}

/// A virtio-mmio slot found in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioMmio {
    pub base: u64,
    pub size: u64,
    /// The interrupt source number (`interrupts`, first cell).
    pub irq: u32,
}

/// Parse the whole tree, every node. Everything is bounds-checked; the limits above bound the cost. Memory: about 4 to 5 KiB a `cpu` node; a boot before the heap has frames uses [`parse_boot`].
pub fn parse(blob: &[u8]) -> Result<Vec<Node>, FdtError> {
    parse_skipping(blob, None)
}

/// The tree **without what is under `/cpus`** (each hart's node and its interrupt controller, `cpu-map`): the nodes the early boot reads (memory, reserved
/// memory, the devices, the interrupt controllers, `/cpus` itself with its `timebase-frequency`). The skipped nodes cost no memory at all, so the parse
/// costs what the rest of the tree costs, not what the hart count does (T340): the early-boot arena never reuses a free, and 4096 harts are about 20 MiB
/// as nodes. The harts are read by [`for_each_cpu`] and [`cpu_intc_harts`], which keep one hart at a time.
pub fn parse_boot(blob: &[u8]) -> Result<Vec<Node>, FdtError> {
    parse_skipping(blob, Some("/cpus"))
}

/// The cost of one skipped node in the stack of open nodes.
const SKIPPED: usize = usize::MAX;

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: indices are the ones this function pushed (`nodes` only grows; `stack` entries name a node or SKIPPED, which is tested before use)
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tree is parsed by boot code only: `dtb::boot_tree` keeps what calls read later)
fn parse_skipping(blob: &[u8], skip_under: Option<&str>) -> Result<Vec<Node>, FdtError> {
    let mut nodes: Vec<Node> = Vec::new();
    // per open node: (index in `nodes` or SKIPPED, the cell counts its children use)
    let mut stack: Vec<(usize, u32, u32)> = Vec::new();
    let mut retained = 0usize;
    walk(blob, |ev| {
        match ev {
            Event::Begin(name) => {
                let (path, ac, sc) = match stack.last() {
                    None => (String::from("/"), 2, 1), // the root; the spec's defaults
                    Some(&(SKIPPED, ..)) => {
                        stack.push((SKIPPED, 0, 0));
                        return Ok(());
                    }
                    Some(&(p, pac, psc)) => {
                        let parent = &nodes[p].path;
                        if skip_under == Some(parent.as_str()) {
                            stack.push((SKIPPED, 0, 0));
                            return Ok(());
                        }
                        let mut path = parent.clone();
                        if !path.ends_with('/') {
                            path.push('/');
                        }
                        path.push_str(name);
                        (path, pac, psc)
                    }
                };
                retained += path.len();
                if retained > MAX_RETAINED {
                    return Err(FdtError::TooBig);
                }
                nodes.push(Node {
                    path,
                    props: Vec::new(),
                    addr_cells: ac,
                    size_cells: sc,
                });
                stack.push((nodes.len() - 1, 2, 1));
            }
            Event::End => {
                stack.pop().ok_or(FdtError::BadStructure)?;
            }
            Event::Prop(pname, value) => {
                let &(ni, _, _) = stack.last().ok_or(FdtError::BadStructure)?;
                if ni == SKIPPED {
                    return Ok(());
                }
                retained += pname.len() + value.len();
                if retained > MAX_RETAINED {
                    return Err(FdtError::TooBig);
                }
                // a node's own cell counts apply to its children
                if pname == "#address-cells" || pname == "#size-cells" {
                    if let Some(w) = value.get(..4) {
                        let v = u32::from_be_bytes([w[0], w[1], w[2], w[3]]);
                        let top = stack.last_mut().ok_or(FdtError::BadStructure)?;
                        if pname == "#address-cells" {
                            top.1 = v;
                        } else {
                            top.2 = v;
                        }
                    }
                }
                nodes[ni].props.push((String::from(pname), value.to_vec()));
            }
        }
        Ok(())
    })?;
    Ok(nodes)
}

/// What a `cpu` node's properties are read through: a parsed [`Node`], or a [`CpuRef`] that borrows the blob.
pub trait Props {
    /// The value of property `name`.
    fn prop(&self, name: &str) -> Option<&[u8]>;

    /// Property `name` as one big-endian 32-bit cell (the first, if it has more).
    fn u32_prop(&self, name: &str) -> Option<u32> {
        be32(self.prop(name)?, 0)
    }

    /// Property `name` as big-endian 32-bit cells (empty if absent; a trailing partial cell is dropped).
    fn cells(&self, name: &str) -> Vec<u32> {
        Cells::new(self.prop(name).unwrap_or(&[])).iter().collect()
    }
}

impl Props for Node {
    fn prop(&self, name: &str) -> Option<&[u8]> {
        Node::prop(self, name)
    }
}

/// One child of `/cpus` as [`for_each_cpu`] hands it over: its name and its own properties, **borrowing the blob** (nothing is allocated for it).
pub struct CpuRef<'a> {
    /// The node's name (`cpu@3`).
    pub name: &'a str,
    props: [(&'a str, &'a [u8]); MAX_PROPS_PER_NODE],
    len: usize,
}

impl Props for CpuRef<'_> {
    fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props
            .get(..self.len)?
            .iter()
            .find(|(n, _)| *n == name)
            .map(|&(_, v)| v)
    }
}

/// Call `each` for every child of the `/cpus` node, one at a time, when the child's node closes (its properties are all known). Nothing is kept
/// between calls and nothing is allocated, whatever the hart count: the tree's harts are read at a cost of one node (T340). The structural limits of
/// [`parse`] (not its retained-byte one: nothing is retained); a tree whose structure is bad is an error, though `each` may already have seen the nodes before the fault.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: `depth` indexes `names` only below MAX_DEPTH, which `walk` enforces before it reports a node
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a `CpuRef` is a few KiB)
pub fn for_each_cpu<'a>(blob: &'a [u8], mut each: impl FnMut(&CpuRef<'a>)) -> Result<(), FdtError> {
    let mut names = [""; MAX_DEPTH];
    let mut depth = 0usize;
    let mut cpu = CpuRef {
        name: "",
        props: [("", &[]); MAX_PROPS_PER_NODE],
        len: 0,
    };
    walk(blob, |ev| {
        match ev {
            Event::Begin(name) => {
                names[depth] = name;
                depth += 1;
                if depth == 3 && names[1] == "cpus" {
                    cpu.name = name;
                    cpu.len = 0;
                }
            }
            Event::Prop(pname, value) => {
                // (the cpu's own properties only: a deeper node's are not its)
                if depth == 3 && names[1] == "cpus" {
                    if let Some(slot) = cpu.props.get_mut(cpu.len) {
                        *slot = (pname, value);
                        cpu.len += 1;
                    }
                }
            }
            Event::End => {
                if depth == 3 && names[1] == "cpus" {
                    each(&cpu);
                }
                depth -= 1;
            }
        }
        Ok(())
    })
}

/// The hart each CPU interrupt controller belongs to: `(phandle of the controller, the `reg` of the cpu node that has it as a child)`, sorted by phandle
/// (the first in tree order wins among equals). What [`crate::aiatree::discover_with`] reads an IMSIC's `interrupts-extended` against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntcHarts(Vec<(u32, u32)>);

impl IntcHarts {
    /// The hart of the controller with phandle `ph`.
    pub fn hart(&self, ph: u32) -> Option<u32> {
        let at = self.0.partition_point(|&(p, _)| p < ph);
        self.0.get(at).filter(|&&(p, _)| p == ph).map(|&(_, h)| h)
    }

    /// The controllers of a parsed tree (what `nodes` has under `/cpus`; empty for a tree from [`parse_boot`]).
    pub fn from_nodes(nodes: &[Node]) -> IntcHarts {
        let mut v = Vec::new();
        for n in nodes {
            let Some(ph) = crate::aiatree::phandle(n).filter(|_| n.path.starts_with("/cpus/"))
            else {
                continue;
            };
            let Some(cpu_path) = n.path.rfind('/').map(|i| &n.path[..i]) else {
                continue;
            };
            let reg = nodes
                .iter()
                .find(|c| c.path == cpu_path)
                .and_then(|c| c.cells("reg").first().copied());
            if let Some(reg) = reg {
                v.push((ph, reg));
            }
        }
        v.sort_by_key(|&(p, _)| p);
        IntcHarts(v)
    }
}

/// [`IntcHarts`] read from the blob, a cpu at a time (T340): a child of a `/cpus` child that has a `phandle` is that cpu's interrupt controller, which is
/// where the RISC-V binding puts it (a node at another depth, or a cpu without a `reg`, is not matched; [`IntcHarts::from_nodes`] reads the same shape from a parsed tree except for a duplicate or malformed phandle). Memory: eight bytes a hart.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: `depth` indexes `names` only below MAX_DEPTH, which `walk` enforces before it reports a node
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn cpu_intc_harts(blob: &[u8]) -> Result<IntcHarts, FdtError> {
    let mut names = [""; MAX_DEPTH];
    let mut depth = 0usize;
    let mut out: Vec<(u32, u32)> = Vec::new();
    // the cpu's `reg`, and where its controllers start in `out` (their hart is filled in when the cpu closes: `reg` may follow its children)
    let mut reg: Option<u32> = None;
    let mut first = 0usize;
    walk(blob, |ev| {
        let in_cpu = depth >= 3 && names[1] == "cpus";
        match ev {
            Event::Begin(name) => {
                names[depth] = name;
                depth += 1;
                if depth == 3 && names[1] == "cpus" {
                    reg = None;
                    first = out.len();
                }
            }
            Event::Prop(pname, value) => {
                if depth == 3 && in_cpu && pname == "reg" {
                    reg = value
                        .get(..4)
                        .map(|w| u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
                } else if depth == 4 && in_cpu && (pname == "phandle" || pname == "linux,phandle") {
                    if let Some(w) = value.get(..4) {
                        out.push((u32::from_be_bytes([w[0], w[1], w[2], w[3]]), u32::MAX));
                    }
                }
            }
            Event::End => {
                if depth == 3 && in_cpu {
                    match reg {
                        Some(r) => {
                            for e in out.get_mut(first..).unwrap_or_default() {
                                e.1 = r;
                            }
                        }
                        None => out.truncate(first),
                    }
                }
                depth -= 1;
            }
        }
        Ok(())
    })?;
    out.sort_by_key(|&(p, _)| p);
    Ok(IntcHarts(out))
}

/// Every `virtio,mmio` slot in the tree, in tree order.
pub fn virtio_mmio(nodes: &[Node]) -> Vec<VirtioMmio> {
    nodes
        .iter()
        .filter(|n| n.is_compatible("virtio,mmio"))
        .filter_map(|n| {
            let (base, size) = n.reg()?;
            Some(VirtioMmio {
                base,
                size,
                irq: n.u32_prop("interrupts")?,
            })
        })
        .collect()
}

/// The total size the header claims (clamped by the caller to what it holds), if it is a tree.
pub fn total_size(head: &[u8]) -> Option<usize> {
    if be32(head, 0)? != MAGIC {
        return None;
    }
    Some(be32(head, 4)? as usize)
}

/// The cache-block sizes the harts declare (`riscv,cbom-block-size` for `cbo.clean`, `cbo.flush` and `cbo.inval`; `riscv,cboz-block-size` for
/// `cbo.zero`), which the system library's data page publishes (AB7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheBlocks {
    pub cbom: u32,
    pub cboz: u32,
}

/// Why the tree's cache-block sizes cannot be used (OD158 (4): the boot stops).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheBlockError {
    /// The tree describes no hart.
    NoHarts,
    /// Hart `hart` (its `reg`) has no such property, or one that is not one cell holding a power of two of at least 4 bytes.
    Missing { hart: u32, prop: &'static str },
    /// Hart `hart` declares `size` where the first hart declares `first`.
    Differ {
        hart: u32,
        prop: &'static str,
        size: u32,
        first: u32,
    },
}

/// The cache-block check, one hart at a time (T340): feed it every hart with [`CacheScan::cache_cpu`], then [`CacheScan::finish`].
#[derive(Debug, Default)]
pub struct CacheScan {
    first: Option<[u32; 2]>,
    fault: Option<CacheBlockError>,
}

impl CacheScan {
    const PROPS: [&'static str; 2] = ["riscv,cbom-block-size", "riscv,cboz-block-size"];

    pub fn new() -> CacheScan {
        CacheScan::default()
    }

    /// Check one `cpu` node (a node without `device_type = "cpu"` is not a hart). The first fault found stays the error.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (`dtb::require_extensions`)
    pub fn cache_cpu(&mut self, cpu: &(impl Props + ?Sized)) {
        if self.fault.is_some() || !crate::isa::has_cpu_type(cpu) {
            return;
        }
        let hart = cpu.u32_prop("reg").unwrap_or(u32::MAX);
        let mut sizes = [0u32; 2];
        for (size, prop) in sizes.iter_mut().zip(Self::PROPS) {
            let Some(v) = cpu
                .prop(prop)
                .filter(|v| v.len() == 4)
                .and_then(|_| cpu.u32_prop(prop))
                .filter(|s| s.is_power_of_two() && *s >= 4)
            else {
                self.fault = Some(CacheBlockError::Missing { hart, prop });
                return;
            };
            *size = v;
        }
        match self.first {
            None => self.first = Some(sizes),
            Some(f) => {
                for ((&size, &want), prop) in sizes.iter().zip(f.iter()).zip(Self::PROPS) {
                    if size != want {
                        self.fault = Some(CacheBlockError::Differ {
                            hart,
                            prop,
                            size,
                            first: want,
                        });
                        return;
                    }
                }
            }
        }
    }

    pub fn finish(self) -> Result<CacheBlocks, CacheBlockError> {
        if let Some(e) = self.fault {
            return Err(e);
        }
        let [cbom, cboz] = self.first.ok_or(CacheBlockError::NoHarts)?;
        Ok(CacheBlocks { cbom, cboz })
    }
}

/// The cache-block sizes every hart of the tree declares (OD158 (4)): every hart (`/cpus/...`, `device_type = "cpu"`) must have both
/// properties, each one cell holding a power of two, and the same values as every other (OD132: the harts are alike). The first fault found
/// is the error.
pub fn cache_block_sizes(nodes: &[Node]) -> Result<CacheBlocks, CacheBlockError> {
    let mut scan = CacheScan::new();
    for cpu in nodes.iter().filter(|n| crate::isa::is_cpu(n)) {
        scan.cache_cpu(cpu);
    }
    scan.finish()
}
