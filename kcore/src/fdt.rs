//! A device-tree reader (S6a-2, S6c): `has_compatible`, an allocation-free scan the kernel uses to
//! tell a PLIC machine from an AIA one, and `parse`, the whole tree for the device manager.
//! Hostile input never panics and costs a bounded amount: every offset is bounds-checked, and the
//! limits below cap nodes, depth, properties, name lengths and the bytes the parse retains.

const MAGIC: u32 = 0xd00d_feed;

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get(at..at + 4)` is a checked slice and `at` is a table offset inside the blob
fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Does the flattened device tree `blob` contain a `compatible` property with the string
/// `name` among its (NUL-separated) values? `false` for anything that is not a well-formed tree.
pub fn has_compatible(blob: &[u8], name: &str) -> bool {
    scan(blob, name).unwrap_or(false)
}

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: every access is through checked `get` slices; `at` advances by small fixed steps inside the structure block
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tree is parsed by boot code only: `dtb::init_chosen` keeps what calls read later)
fn scan(blob: &[u8], name: &str) -> Option<bool> {
    if be32(blob, 0)? != MAGIC {
        return None;
    }
    let total = be32(blob, 4)? as usize;
    let off_struct = be32(blob, 8)? as usize;
    let off_strings = be32(blob, 12)? as usize;
    let size_struct = be32(blob, 36)? as usize;
    let blob = blob.get(..total)?;
    let strings = blob.get(off_strings..)?;
    let structure = blob.get(off_struct..off_struct.checked_add(size_struct)?)?;
    let mut at = 0usize;
    loop {
        match be32(structure, at)? {
            1 => {
                // FDT_BEGIN_NODE: a NUL-terminated name, padded to 4
                let rest = structure.get(at + 4..)?;
                let len = rest.iter().position(|&b| b == 0)?;
                at = at.checked_add(4 + (len + 1).next_multiple_of(4))?;
            }
            2 => at += 4, // FDT_END_NODE
            3 => {
                // FDT_PROP: length, name offset, value
                let len = be32(structure, at + 4)? as usize;
                let nameoff = be32(structure, at + 8)? as usize;
                let value = structure.get(at + 12..at.checked_add(12)?.checked_add(len)?)?;
                let pname = strings.get(nameoff..)?;
                let pend = pname.iter().position(|&b| b == 0)?;
                if &pname[..pend] == b"compatible"
                    && value.split(|&b| b == 0).any(|s| s == name.as_bytes())
                {
                    return Some(true);
                }
                at = at.checked_add(12 + len.next_multiple_of(4))?;
            }
            4 => at += 4,            // FDT_NOP
            9 => return Some(false), // FDT_END
            _ => return None,
        }
    }
}

// ---- the early devices (PL5b): allocation-free, because the console is needed before the heap exists ----

/// Deepest nesting the allocation-free walker follows (the same bound as the whole-tree parse).
const WALK_DEPTH: usize = MAX_DEPTH;
const MAX_DEPTH_EARLY: usize = MAX_DEPTH;

/// What `walk_props` calls for each property: the node's path components, its parent's cell counts, the property name and value.
type PropVisitor<'a, 'f> = dyn FnMut(&[&'a str], (u32, u32), &'a str, &'a [u8]) + 'f;

/// What `node_at` collects about a node: its `reg` (the first range), `compatible`, and whether anything about it makes it unusable as a
/// plain byte-register device (a disabled `status`, a `reg-shift` other than 0, a `reg-io-width` other than 1).
struct NodeFacts<'a> {
    reg: Option<(u64, u64)>,
    compat: Option<&'a [u8]>,
    unusable: bool,
}

/// Walk every property of the tree without allocating: `f(path, cells, name, value)` is called for each, where `path` is the node's name
/// components from the root (`["soc", "serial@10000000"]`; the root itself is `[]`) and `cells` is the pair `(#address-cells,
/// #size-cells)` its parent gave its children (the specification's defaults, 2 and 1, until a parent says otherwise; properties come
/// before child nodes in the format, so the counts are known when the children are met). A malformed tree ends the walk.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: every access is through checked `get` slices or a depth checked against WALK_DEPTH; `at` advances inside the structure block
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tree is parsed by boot code only)
fn walk_props<'a>(blob: &'a [u8], f: &mut PropVisitor<'a, '_>) -> Option<()> {
    if be32(blob, 0)? != MAGIC {
        return None;
    }
    let total = be32(blob, 4)? as usize;
    let off_struct = be32(blob, 8)? as usize;
    let off_strings = be32(blob, 12)? as usize;
    let size_struct = be32(blob, 36)? as usize;
    let blob = blob.get(..total)?;
    let strings = blob.get(off_strings..)?;
    let structure = blob.get(off_struct..off_struct.checked_add(size_struct)?)?;
    let mut names: [&str; WALK_DEPTH] = [""; WALK_DEPTH];
    // cells[d]: the counts the node at depth d gives its children
    let mut cells = [(2u32, 1u32); WALK_DEPTH + 1];
    let mut depth = 0usize; // 0 before the root; the root is depth 1
    let mut at = 0usize;
    loop {
        match be32(structure, at)? {
            1 => {
                let rest = structure.get(at + 4..)?;
                let len = rest.iter().position(|&b| b == 0)?;
                let name = core::str::from_utf8(&rest[..len]).ok()?;
                at = at.checked_add(4 + (len + 1).next_multiple_of(4))?;
                if depth >= WALK_DEPTH {
                    return None;
                }
                if depth >= 1 {
                    names[depth - 1] = name;
                }
                depth += 1;
                cells[depth] = (2, 1);
            }
            2 => {
                depth = depth.checked_sub(1)?;
                at += 4;
            }
            3 => {
                if depth == 0 {
                    return None; // a property outside any node
                }
                let len = be32(structure, at + 4)? as usize;
                let nameoff = be32(structure, at + 8)? as usize;
                let value = structure.get(at + 12..at.checked_add(12)?.checked_add(len)?)?;
                let pname = strings.get(nameoff..)?;
                let pend = pname.iter().position(|&b| b == 0)?;
                let pname = core::str::from_utf8(&pname[..pend]).ok()?;
                if pname == "#address-cells" {
                    cells[depth] = (be32(value, 0)?, cells[depth].1);
                } else if pname == "#size-cells" {
                    cells[depth] = (cells[depth].0, be32(value, 0)?);
                }
                // the parent's counts apply to this node's `reg`
                let parent = cells[depth.saturating_sub(1)];
                let path: &[&str] = names.get(..depth.saturating_sub(1))?;
                f(path, parent, pname, value);
                at = at.checked_add(12 + len.next_multiple_of(4))?;
            }
            4 => at += 4,
            9 => return Some(()),
            _ => return None,
        }
    }
}

/// The first `(address, size)` of a `reg` value written with the given cell counts (one or two cells each; a size of zero cells reads as 0).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get` is checked; the cell counts are at most 2, so the offsets are at most 16
fn first_reg(v: &[u8], (a, s): (u32, u32)) -> Option<(u64, u64)> {
    if a == 0 || a > 2 || s > 2 {
        return None;
    }
    let cell = |at: usize, n: u32| -> Option<u64> {
        let mut x = 0u64;
        for k in 0..n as usize {
            let w = u32::from_be_bytes(v.get(at + 4 * k..at + 4 * k + 4)?.try_into().ok()?);
            x = (x << 32) | u64::from(w);
        }
        Some(x)
    };
    Some((cell(0, a)?, cell(4 * a as usize, s)?))
}

/// Does one node name match one component of a path string? A component written without a unit address (`serial`) names the node
/// `serial@10000000` (the specification's rule); one written with it must match exactly.
fn component_is(name: &str, want: &str) -> bool {
    name == want
        || (!want.contains('@') && name.contains('@') && name.split('@').next() == Some(want))
}

/// Does `path` (a node's name components from the root) equal the absolute path string `want` (`/soc/serial@10000000`, or `/soc/serial`)?
/// No wildcards.
fn path_is(path: &[&str], want: &str) -> bool {
    let Some(rest) = want.strip_prefix('/') else {
        return false;
    };
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    for c in path {
        match parts.next() {
            Some(p) if component_is(c, p) => {}
            _ => return false,
        }
    }
    parts.next().is_none()
}

/// The facts about the node at an absolute path (collected by walking the whole tree: properties arrive node by node).
fn node_at<'a>(blob: &'a [u8], want: &str) -> Option<NodeFacts<'a>> {
    let mut f = NodeFacts {
        reg: None,
        compat: None,
        unusable: false,
    };
    walk_props(blob, &mut |path, cells, name, value| {
        if path_is(path, want) {
            match name {
                "reg" => f.reg = first_reg(value, cells),
                "compatible" => f.compat = Some(value),
                "status" => {
                    let st = value.split(|&b| b == 0).next().unwrap_or(&[]);
                    f.unusable |= st != b"okay" && st != b"ok";
                }
                "reg-shift" => f.unusable |= be32(value, 0) != Some(0),
                "reg-io-width" => f.unusable |= be32(value, 0) != Some(1),
                _ => {}
            }
        }
    })?;
    Some(f)
}

/// Where the seeds firmware leaves in `/chosen` are in the blob (HD1): the `(offset, length)` of the value of `rng-seed` and of
/// `kaslr-seed`, either absent. The kernel reads them for its entropy pool and then zeroes them in the copy it hands to the device manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChosenSeeds {
    pub rng_seed: Option<(usize, usize)>,
    pub kaslr_seed: Option<(usize, usize)>,
}

/// Where `/chosen/<name>` lies in the blob, as `(offset, length)` (the value's bytes, in place). `None` for no such property or a blob that is
/// not a device tree.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a value slice lies inside the blob, so its address is not below the blob's
pub fn chosen_prop_at(blob: &[u8], name: &str) -> Option<(usize, usize)> {
    let mut found = None;
    let base = blob.as_ptr() as usize;
    walk_props(blob, &mut |path, _, n, value| {
        if path == ["chosen"] && n == name {
            found = Some((value.as_ptr() as usize - base, value.len()));
        }
    })?;
    found
}

/// Find the seed properties of `/chosen`. `None` for a blob that is not a device tree.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a value slice lies inside the blob, so its address is not below the blob's
pub fn chosen_seeds(blob: &[u8]) -> Option<ChosenSeeds> {
    let mut found = ChosenSeeds::default();
    let base = blob.as_ptr() as usize;
    walk_props(blob, &mut |path, _, name, value| {
        if path == ["chosen"] {
            let at = Some((value.as_ptr() as usize - base, value.len()));
            match name {
                "rng-seed" => found.rng_seed = at,
                "kaslr-seed" => found.kaslr_seed = at,
                _ => {}
            }
        }
    })?;
    Some(found)
}

/// The base address of the console UART the tree names: `/chosen/stdout-path` (an absolute path or an alias from `/aliases`, either with
/// `:options` after it) naming a node whose `compatible` is an NS16550, whose `status` is not disabled, whose registers are the plain
/// byte-wide, stride-one kind the kernel drives (`reg-shift` and `reg-io-width` absent or 0 and 1), and whose `reg` gives the base. `None`
/// when the tree names no console, names one the kernel cannot drive or is malformed: the caller falls back to the firmware's console.
pub fn console_base(blob: &[u8]) -> Option<u64> {
    let mut stdout: Option<&str> = None;
    walk_props(blob, &mut |path, _, name, value| {
        if path == ["chosen"] && name == "stdout-path" {
            stdout = core::str::from_utf8(value.split(|&b| b == 0).next().unwrap_or(&[])).ok();
        }
    })?;
    let want = stdout?.split(':').next()?;
    let want = if want.starts_with('/') {
        want
    } else {
        // an alias: its value is the path (no table of aliases: one more walk for this one key)
        let mut target: Option<&str> = None;
        walk_props(blob, &mut |path, _, name, value| {
            if path == ["aliases"] && name == want {
                target = core::str::from_utf8(value.split(|&b| b == 0).next().unwrap_or(&[])).ok();
            }
        })?;
        target?
    };
    let f = node_at(blob, want)?;
    let is_16550 = f
        .compat?
        .split(|&b| b == 0)
        .any(|c| c == b"ns16550a" || c == b"ns16550");
    if is_16550 && !f.unusable {
        f.reg.map(|r| r.0)
    } else {
        None
    }
}

/// Is `word` one of the space-separated words of `/chosen/bootargs`? Allocation-free (the boot words that must act before the heap exists).
pub fn bootarg_present(blob: &[u8], word: &str) -> bool {
    let mut found = false;
    let _ = walk_props(blob, &mut |path, _, name, value| {
        if path == ["chosen"] && name == "bootargs" {
            found |= value
                .split(|&b| b == 0 || b == b' ')
                .any(|w| w == word.as_bytes());
        }
    });
    found
}

/// The base address of the test finisher, a SiFive test device (`sifive,test1` or `sifive,test0`): the way a headless test run says pass or
/// fail. `None` when the tree has none (real hardware): the kernel then ends through the firmware.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (boot)
pub fn test_finisher_base(blob: &[u8]) -> Option<u64> {
    // pass one: the path of the first node whose compatible names a SiFive test device (`reg` may come before `compatible` in a node, so
    // the address is read in a second pass)
    let mut found: Option<([&str; MAX_DEPTH_EARLY], usize)> = None;
    walk_props(blob, &mut |path, _, name, value| {
        let matches = name == "compatible"
            && value
                .split(|&b| b == 0)
                .any(|c| c == b"sifive,test1" || c == b"sifive,test0");
        if matches && found.is_none() {
            let mut copy = [""; MAX_DEPTH_EARLY];
            for (d, c) in copy.iter_mut().zip(path.iter()) {
                *d = c;
            }
            found = Some((copy, path.len()));
        }
    })?;
    let (comps, len) = found?;
    let mut reg: Option<u64> = None;
    walk_props(blob, &mut |path, cells, name, value| {
        if name == "reg" && path == comps.get(..len).unwrap_or(&[]) {
            reg = first_reg(value, cells).map(|r| r.0);
        }
    })?;
    reg
}

// ---- the whole tree (S6c) ----

use alloc::string::String;
use alloc::vec::Vec;

/// Limits that bound what a hostile tree can cost. They leave room for a machine of `harts::MAX_HARTS` (4096) harts (OD279): two nodes
/// each (the cpu and its interrupt controller) and a few hundred bytes of properties, and the rest of the tree on top.
pub const MAX_NODES: usize = 16384;
pub const MAX_DEPTH: usize = 16;
pub const MAX_PROPS_PER_NODE: usize = 64;
/// Longest node name and property name accepted (the specification says 31; QEMU's are shorter).
pub const MAX_NAME: usize = 128;
/// Most bytes the parse may retain in all (paths, property names and values together).
pub const MAX_RETAINED: usize = 8 * 1024 * 1024;
/// The longest tree the boot reads and `resource_dtb` shares (OD279, T342: a 4096-hart tree is about 0.7 KiB a hart as a blob, and the host test
/// `a_4096_hart_tree_is_read_by_the_early_boot_in_a_fraction_of_the_arena` holds it under this); a larger one is refused at boot. The one number, in `abi`.
pub const MAX_BOOT_DTB_BYTES: usize = abi::limits::MAX_DTB_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdtError {
    /// Not a flattened device tree (magic, version, sizes, offsets).
    BadHeader,
    /// The structure block is malformed or runs off the end.
    BadStructure,
    /// More nodes, deeper nesting or more properties than the limits allow.
    TooBig,
}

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
        let v = self.prop(name)?;
        Some(u32::from_be_bytes(v.get(..4)?.try_into().ok()?))
    }

    /// Does `compatible` list `name`?
    pub fn is_compatible(&self, name: &str) -> bool {
        self.prop("compatible")
            .is_some_and(|v| v.split(|&b| b == 0).any(|s| s == name.as_bytes()))
    }

    /// The first `(address, size)` of `reg`, decoded with the parent's cell counts.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get` is checked; k is below the cell count read from the blob
    pub fn reg(&self) -> Option<(u64, u64)> {
        let v = self.prop("reg")?;
        let cell = |at: usize, n: u32| -> Option<u64> {
            let mut x = 0u64;
            for k in 0..n as usize {
                let w = u32::from_be_bytes(v.get(at + 4 * k..at + 4 * k + 4)?.try_into().ok()?);
                x = x.checked_shl(32)? | u64::from(w);
            }
            Some(x)
        };
        if self.addr_cells == 0 || self.addr_cells > 2 || self.size_cells > 2 {
            return None;
        }
        let a = cell(0, self.addr_cells)?;
        let s = cell(4 * self.addr_cells as usize, self.size_cells)?;
        Some((a, s))
    }
}

impl Node {
    /// A property read as big-endian 32-bit cells (empty if absent; a trailing partial cell is dropped).
    pub fn cells(&self, name: &str) -> Vec<u32> {
        self.prop(name)
            .map(|v| {
                v.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_be_bytes(*c))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every `(address, size)` pair of `reg`, decoded with the parent's cell counts (a node with several ranges, like a machine with two
    /// banks of RAM, lists them all). Empty if there is no `reg` or the cell counts are unusable.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get` is checked; k is below the cell count read from the blob; the entry size is at most 16 bytes
    pub fn regs(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let Some(v) = self.prop("reg") else {
            return out;
        };
        if self.addr_cells == 0 || self.addr_cells > 2 || self.size_cells > 2 {
            return out;
        }
        let cell = |at: usize, n: u32| -> Option<u64> {
            let mut x = 0u64;
            for k in 0..n as usize {
                let w = u32::from_be_bytes(v.get(at + 4 * k..at + 4 * k + 4)?.try_into().ok()?);
                x = x.checked_shl(32)? | u64::from(w);
            }
            Some(x)
        };
        let entry = 4 * (self.addr_cells + self.size_cells) as usize;
        let mut at = 0;
        while at + entry <= v.len() {
            let (Some(a), Some(s)) = (
                cell(at, self.addr_cells),
                cell(at + 4 * self.addr_cells as usize, self.size_cells),
            ) else {
                break;
            };
            out.push((a, s));
            at += entry;
        }
        out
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

/// One thing the structure block says, in order (what [`walk`] hands its callback).
#[derive(Clone, Copy)]
enum Event<'a> {
    /// A node opens: its name (the root's is empty).
    Begin(&'a str),
    /// A property of the innermost open node.
    Prop(&'a str, &'a [u8]),
    /// The innermost open node closes.
    End,
}

/// Walk the structure block of `blob`, calling `f` for each node opening, property and node closing, in tree order. **Allocation-free**: the events borrow
/// the blob. It checks the header and every offset, and enforces the limits that need no memory ([`MAX_NODES`], [`MAX_DEPTH`], [`MAX_PROPS_PER_NODE`],
/// [`MAX_NAME`]); the parse's retained-byte limit is the parse's own. `f` returning an error stops the walk with it.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: the blob is boot-loader data: every access is through checked `get` slices and offsets advance inside the structure block (a bad blob is an Err, fuzzed in fdt_golden)
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the callers' closures are inlined into it)
fn walk<'a>(
    blob: &'a [u8],
    mut f: impl FnMut(Event<'a>) -> Result<(), FdtError>,
) -> Result<(), FdtError> {
    if be32(blob, 0) != Some(MAGIC) {
        return Err(FdtError::BadHeader);
    }
    let total = be32(blob, 4).ok_or(FdtError::BadHeader)? as usize;
    let off_struct = be32(blob, 8).ok_or(FdtError::BadHeader)? as usize;
    let off_strings = be32(blob, 12).ok_or(FdtError::BadHeader)? as usize;
    let size_strings = be32(blob, 32).ok_or(FdtError::BadHeader)? as usize;
    let size_struct = be32(blob, 36).ok_or(FdtError::BadHeader)? as usize;
    let blob = blob.get(..total).ok_or(FdtError::BadHeader)?;
    let strings = blob
        .get(
            off_strings
                ..off_strings
                    .checked_add(size_strings)
                    .ok_or(FdtError::BadHeader)?,
        )
        .ok_or(FdtError::BadHeader)?;
    let structure = blob
        .get(
            off_struct
                ..off_struct
                    .checked_add(size_struct)
                    .ok_or(FdtError::BadHeader)?,
        )
        .ok_or(FdtError::BadHeader)?;
    let bad = FdtError::BadStructure;
    // the properties each open node has had so far (a node's properties may follow its children's: the count is the node's whole)
    let mut props = [0u16; MAX_DEPTH];
    let mut depth = 0usize;
    let mut nodes = 0usize;
    let mut at = 0usize;
    loop {
        match be32(structure, at).ok_or(bad)? {
            1 => {
                let rest = structure.get(at + 4..).ok_or(bad)?;
                let len = rest.iter().position(|&b| b == 0).ok_or(bad)?;
                if len > MAX_NAME {
                    return Err(FdtError::TooBig);
                }
                let name = core::str::from_utf8(&rest[..len]).map_err(|_| bad)?;
                at = at
                    .checked_add(4 + (len + 1).next_multiple_of(4))
                    .ok_or(bad)?;
                if nodes >= MAX_NODES || depth >= MAX_DEPTH {
                    return Err(FdtError::TooBig);
                }
                nodes += 1;
                props[depth] = 0;
                depth += 1;
                f(Event::Begin(name))?;
            }
            2 => {
                if depth == 0 {
                    return Err(bad);
                }
                depth -= 1;
                at += 4;
                f(Event::End)?;
            }
            3 => {
                let len = be32(structure, at + 4).ok_or(bad)? as usize;
                let nameoff = be32(structure, at + 8).ok_or(bad)? as usize;
                let end = at
                    .checked_add(12)
                    .and_then(|x| x.checked_add(len))
                    .ok_or(bad)?;
                let value = structure.get(at + 12..end).ok_or(bad)?;
                let pname = strings.get(nameoff..).ok_or(bad)?;
                let pend = pname.iter().position(|&b| b == 0).ok_or(bad)?;
                if pend > MAX_NAME {
                    return Err(FdtError::TooBig);
                }
                let pname = core::str::from_utf8(&pname[..pend]).map_err(|_| bad)?;
                let top = depth.checked_sub(1).ok_or(bad)?;
                if usize::from(props[top]) >= MAX_PROPS_PER_NODE {
                    return Err(FdtError::TooBig);
                }
                props[top] += 1;
                at = at.checked_add(12 + len.next_multiple_of(4)).ok_or(bad)?;
                f(Event::Prop(pname, value))?;
            }
            4 => at += 4,
            9 => return if depth == 0 { Ok(()) } else { Err(bad) },
            _ => return Err(bad),
        }
    }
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
        let v = self.prop(name)?;
        Some(u32::from_be_bytes(v.get(..4)?.try_into().ok()?))
    }

    /// Property `name` as big-endian 32-bit cells (empty if absent; a trailing partial cell is dropped).
    fn cells(&self, name: &str) -> Vec<u32> {
        self.prop(name)
            .map(|v| {
                v.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_be_bytes(*c))
                    .collect()
            })
            .unwrap_or_default()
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// A tiny tree: root { plic { compatible = "riscv,plic0" } soc { compatible = "simple-bus", "x" } }
    fn tree(compat: &[&[u8]]) -> Vec<u8> {
        let strings = b"compatible\0";
        let mut st: Vec<u8> = vec![];
        let w = |v: &mut Vec<u8>, x: u32| v.extend(x.to_be_bytes());
        w(&mut st, 1);
        st.extend(b"\0\0\0\0"); // root: empty name, padded
        w(&mut st, 1);
        st.extend(b"plic\0\0\0\0");
        let mut value = vec![];
        for c in compat {
            value.extend(*c);
            value.push(0);
        }
        w(&mut st, 3);
        w(&mut st, value.len() as u32);
        w(&mut st, 0);
        st.extend(&value);
        while !st.len().is_multiple_of(4) {
            st.push(0);
        }
        w(&mut st, 2);
        w(&mut st, 2);
        w(&mut st, 9);
        let off_struct = 40usize;
        let off_strings = off_struct + st.len();
        let total = off_strings + strings.len();
        let mut b = vec![];
        for x in [
            MAGIC,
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
        b.extend(strings);
        b
    }

    #[test]
    fn finds_a_compatible_string_among_several() {
        let t = tree(&[b"sifive,plic-1.0.0", b"riscv,plic0"]);
        assert!(has_compatible(&t, "riscv,plic0"));
        assert!(has_compatible(&t, "sifive,plic-1.0.0"));
        assert!(!has_compatible(&t, "riscv,aplic"));
        assert!(!has_compatible(&t, "riscv,plic"), "no prefix matches");
    }

    #[test]
    fn hostile_input_never_panics() {
        let t = tree(&[b"riscv,plic0"]);
        // every truncation and every single-byte corruption
        for n in 0..t.len() {
            let _ = has_compatible(&t[..n], "riscv,plic0");
        }
        for i in 0..t.len() {
            for v in [0u8, 1, 0x7f, 0xff] {
                let mut c = t.clone();
                c[i] = v;
                let _ = has_compatible(&c, "riscv,plic0");
            }
        }
        assert!(!has_compatible(&[], "x"));
        assert!(!has_compatible(&[0xd0, 0x0d, 0xfe], "x"));
    }
}
