//! A device-tree reader (S6a-2, S6c, FA3): `has_compatible` and the other scans, which allocate nothing and which the kernel uses to tell a PLIC machine
//! from an AIA one; `walk`, which the kernel's `parse` collects the whole tree with; and [`Fdt`], a cursor over the nodes that borrows the blob, which user
//! space (the device manager) reads the tree with. Hostile input never panics and costs a bounded amount: every offset is bounds-checked, and the
//! limits below cap nodes, depth, properties and name lengths.

/// The magic number of a flattened device tree.
pub const MAGIC: u32 = 0xd00d_feed;

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `get(at..at + 4)` is a checked slice and `at` is a table offset inside the blob
/// The big-endian word at byte `at` of `b`, if it is inside it.
pub fn be32(b: &[u8], at: usize) -> Option<u32> {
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

// ---- the whole tree: the limits and the walk (S6c) ----

/// Limits that bound what a hostile tree can cost. They leave room for a machine of `harts::MAX_HARTS` (4096) harts (OD279): two nodes
/// each (the cpu and its interrupt controller) and a few hundred bytes of properties, and the rest of the tree on top.
pub const MAX_NODES: usize = 16384;
pub const MAX_DEPTH: usize = 16;
pub const MAX_PROPS_PER_NODE: usize = 64;
/// Longest node name and property name accepted (the specification says 31; QEMU's are shorter).
pub const MAX_NAME: usize = 128;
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

/// One thing the structure block says, in order (what [`walk`] hands its callback).
#[derive(Clone, Copy)]
pub enum Event<'a> {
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
pub fn walk<'a>(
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
                // (the specification forbids an empty name below the root and a `/` in a name: a path made of names would not mean one node)
                if (name.is_empty() && depth > 0) || name.contains('/') {
                    return Err(bad);
                }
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

// ---- a tree read in place (FA3) ----

/// The cells of a property: big-endian 32-bit words over the property's bytes (a trailing partial cell is dropped). Nothing is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cells<'a>(&'a [u8]);

impl<'a> Cells<'a> {
    /// The cells of `bytes`.
    pub fn new(bytes: &'a [u8]) -> Cells<'a> {
        Cells(bytes)
    }

    /// How many whole cells there are.
    pub fn len(&self) -> usize {
        self.0.len() / 4
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Cell `i`.
    pub fn get(&self, i: usize) -> Option<u32> {
        let at = i.checked_mul(4)?;
        be32(self.0, at)
    }

    /// The first cell.
    pub fn first(&self) -> Option<u32> {
        self.get(0)
    }

    /// The cells in order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + Clone + 'a {
        self.0
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
    }
}

impl PartialEq<[u32]> for Cells<'_> {
    fn eq(&self, other: &[u32]) -> bool {
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a == *b)
    }
}

impl<const N: usize> PartialEq<[u32; N]> for Cells<'_> {
    fn eq(&self, other: &[u32; N]) -> bool {
        *self == other[..]
    }
}

/// One `reg` entry's value as `cells` cells (one or two), or `None` if the bytes do not hold it.
fn reg_cell(v: &[u8], at: usize, cells: u32) -> Option<u64> {
    let mut x = 0u64;
    for k in 0..cells as usize {
        let w = be32(v, at.checked_add(k.checked_mul(4)?)?)?;
        x = x.checked_shl(32)? | u64::from(w);
    }
    Some(x)
}

/// The first `(address, size)` of a `reg` value, decoded with the cell counts of the parent (`addr_cells` of one or two, `size_cells` of at most two).
pub fn first_reg_of(v: &[u8], addr_cells: u32, size_cells: u32) -> Option<(u64, u64)> {
    if addr_cells == 0 || addr_cells > 2 || size_cells > 2 {
        return None;
    }
    let a = reg_cell(v, 0, addr_cells)?;
    let s = reg_cell(v, (addr_cells as usize).checked_mul(4)?, size_cells)?;
    Some((a, s))
}

/// Every `(address, size)` pair of a `reg` value (a node with several ranges, like a machine with two banks of RAM, lists them all). Empty if the cell
/// counts are unusable.
#[derive(Debug, Clone)]
pub struct Regs<'a> {
    v: &'a [u8],
    at: usize,
    addr_cells: u32,
    size_cells: u32,
}

impl<'a> Regs<'a> {
    /// The pairs of `v`, decoded with the parent's cell counts.
    pub fn new(v: &'a [u8], addr_cells: u32, size_cells: u32) -> Regs<'a> {
        let usable = addr_cells != 0 && addr_cells <= 2 && size_cells <= 2;
        Regs {
            v: if usable { v } else { &[] },
            at: 0,
            addr_cells,
            size_cells,
        }
    }
}

impl Iterator for Regs<'_> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        let entry = (self.addr_cells as usize)
            .checked_add(self.size_cells as usize)?
            .checked_mul(4)?;
        let end = self.at.checked_add(entry)?;
        if end > self.v.len() {
            return None;
        }
        let a = reg_cell(self.v, self.at, self.addr_cells)?;
        let s = reg_cell(
            self.v,
            self.at
                .checked_add((self.addr_cells as usize).checked_mul(4)?)?,
            self.size_cells,
        )?;
        self.at = end;
        Some((a, s))
    }
}

/// What a node is read through (a node of a [`Fdt`], or kcore's owned `Node`): its place in the tree, its properties and the cell counts its own `reg` is
/// written in. **A node's place is its names, not one string**: a path is the open nodes' names joined, which a blob does not hold, and building one in
/// every node would make every node a few KiB.
pub trait TreeNode {
    /// How many names the path has: the root's is 0, `/soc`'s is 1, `/soc/virtio_mmio@10001000`'s is 2.
    fn depth(&self) -> usize;
    /// The `i`-th name of the path (`soc` for `/soc/x` at 0); `None` from `depth()` on.
    fn name(&self, i: usize) -> Option<&str>;
    /// The value of property `name`.
    fn prop(&self, name: &str) -> Option<&[u8]>;
    /// The parent's `#address-cells`: the cell count of the address in this node's `reg`.
    fn addr_cells(&self) -> u32;
    /// The parent's `#size-cells`.
    fn size_cells(&self) -> u32;

    /// Property `name` as one big-endian 32-bit cell (the first, if it has more).
    fn u32_prop(&self, name: &str) -> Option<u32> {
        be32(self.prop(name)?, 0)
    }

    /// Does `compatible` list `name`?
    fn is_compatible(&self, name: &str) -> bool {
        self.prop("compatible")
            .is_some_and(|v| v.split(|&b| b == 0).any(|s| s == name.as_bytes()))
    }

    /// A property read as big-endian 32-bit cells (empty if absent; a trailing partial cell is dropped).
    fn cells(&self, name: &str) -> Cells<'_> {
        Cells(self.prop(name).unwrap_or(&[]))
    }

    /// The first `(address, size)` of `reg`, decoded with the parent's cell counts.
    fn reg(&self) -> Option<(u64, u64)> {
        first_reg_of(self.prop("reg")?, self.addr_cells(), self.size_cells())
    }

    /// Every `(address, size)` pair of `reg`. Empty if there is no `reg` or the cell counts are unusable.
    fn regs(&self) -> Regs<'_> {
        Regs::new(
            self.prop("reg").unwrap_or(&[]),
            self.addr_cells(),
            self.size_cells(),
        )
    }

    /// Is the node's path `path` (`/`, `/soc`, `/soc/virtio_mmio@10001000`)?
    fn path_is(&self, path: &str) -> bool {
        let Some(rest) = path.strip_prefix('/') else {
            return false;
        };
        if rest.is_empty() {
            return self.depth() == 0;
        }
        let mut want = rest.split('/');
        (0..self.depth()).all(|i| want.next().is_some_and(|w| self.name(i) == Some(w)))
            && want.next().is_none()
    }

    /// Does the node's path begin with the names of `other`'s (a node is its own ancestor here)?
    fn is_under(&self, other: &impl TreeNode) -> bool {
        other.depth() <= self.depth() && (0..other.depth()).all(|i| self.name(i) == other.name(i))
    }

    /// The path as text (`/soc/virtio_mmio@10001000`) for a message or a test; nothing in the readers needs it.
    fn display_path(&self) -> DisplayPath<'_, Self>
    where
        Self: Sized,
    {
        DisplayPath(self)
    }
}

impl<T: TreeNode + ?Sized> TreeNode for &T {
    fn depth(&self) -> usize {
        (**self).depth()
    }
    fn name(&self, i: usize) -> Option<&str> {
        (**self).name(i)
    }
    fn prop(&self, name: &str) -> Option<&[u8]> {
        (**self).prop(name)
    }
    fn addr_cells(&self) -> u32 {
        (**self).addr_cells()
    }
    fn size_cells(&self) -> u32 {
        (**self).size_cells()
    }
}

/// A node's path as text ([`TreeNode::display_path`]).
pub struct DisplayPath<'a, N: TreeNode>(&'a N);

impl<N: TreeNode> core::fmt::Display for DisplayPath<'_, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.depth() == 0 {
            return f.write_str("/");
        }
        for i in 0..self.0.depth() {
            write!(f, "/{}", self.0.name(i).unwrap_or(""))?;
        }
        Ok(())
    }
}

/// A device tree to look into: its nodes in tree order, and one by path.
pub trait Tree {
    /// A node of the tree.
    type Node<'t>: TreeNode
    where
        Self: 't;
    /// The nodes in order.
    type Nodes<'t>: Iterator<Item = Self::Node<'t>>
    where
        Self: 't;

    /// Every node, the root first.
    fn nodes(&self) -> Self::Nodes<'_>;

    /// The node at `path`.
    fn find(&self, path: &str) -> Option<Self::Node<'_>> {
        self.nodes().find(|n| n.path_is(path))
    }

    /// The ancestor of `n` that is `depth` names deep (`n`'s own names up to `depth`): the root at 0.
    fn ancestor(&self, n: &impl TreeNode, depth: usize) -> Option<Self::Node<'_>> {
        self.nodes()
            .find(|a| a.depth() == depth && (0..depth).all(|i| a.name(i) == n.name(i)))
    }
}

/// A flattened device tree **read in place**: nothing is copied out of the blob and nothing is allocated. [`Fdt::new`] checks the whole structure once (with
/// [`walk`]'s checks and limits); after that [`Fdt::nodes`] and [`Fdt::find`] cannot meet a fault.
#[derive(Debug, Clone, Copy)]
pub struct Fdt<'a> {
    structure: &'a [u8],
    strings: &'a [u8],
}

/// The structure and strings blocks of `blob`, after the header's checks.
fn blocks(blob: &[u8]) -> Result<(&[u8], &[u8]), FdtError> {
    if be32(blob, 0) != Some(MAGIC) {
        return Err(FdtError::BadHeader);
    }
    let word = |at: usize| {
        be32(blob, at)
            .map(|w| w as usize)
            .ok_or(FdtError::BadHeader)
    };
    let total = word(4)?;
    let (off_struct, off_strings) = (word(8)?, word(12)?);
    let (size_strings, size_struct) = (word(32)?, word(36)?);
    let blob = blob.get(..total).ok_or(FdtError::BadHeader)?;
    let range = |off: usize, size: usize| {
        blob.get(off..off.checked_add(size).ok_or(FdtError::BadHeader)?)
            .ok_or(FdtError::BadHeader)
    };
    Ok((
        range(off_struct, size_struct)?,
        range(off_strings, size_strings)?,
    ))
}

impl<'a> Fdt<'a> {
    /// Read the tree in `blob`: the header, every offset and the structure, with the limits of [`walk`]. Allocation-free.
    pub fn new(blob: &'a [u8]) -> Result<Fdt<'a>, FdtError> {
        let (structure, strings) = blocks(blob)?;
        walk(blob, |_| Ok(()))?;
        Ok(Fdt { structure, strings })
    }

    /// Every node in tree order, the root first. Each is a view into the blob.
    pub fn nodes(&self) -> Nodes<'a> {
        Nodes {
            fdt: *self,
            at: 0,
            depth: 0,
            names: [""; MAX_DEPTH],
            cells: [(2, 1); MAX_DEPTH],
            done: false,
        }
    }

    /// The node at `path` (`/`, `/soc`, `/soc/virtio_mmio@10001000`).
    pub fn find(&self, path: &str) -> Option<Node<'a>> {
        self.nodes().find(|n| n.path_is(path))
    }
}

impl<'a> Tree for Fdt<'a> {
    type Node<'t>
        = Node<'a>
    where
        Self: 't;
    type Nodes<'t>
        = Nodes<'a>
    where
        Self: 't;

    fn nodes(&self) -> Nodes<'a> {
        Fdt::nodes(self)
    }
}

/// A token of the structure block of a tree [`Fdt::new`] checked: the tag and where the next token starts.
fn token(structure: &[u8], at: usize) -> Option<(u32, usize)> {
    Some((be32(structure, at)?, at.checked_add(4)?))
}

/// The NUL-terminated string at `at` of `bytes`.
fn cstr(bytes: &[u8], at: usize) -> Option<&str> {
    let rest = bytes.get(at..)?;
    let len = rest.iter().position(|&b| b == 0)?;
    core::str::from_utf8(rest.get(..len)?).ok()
}

/// The NUL-terminated name at `at` (a node's, after its tag) and where the padded name ends.
fn name_at(structure: &[u8], at: usize) -> Option<(&str, usize)> {
    let name = cstr(structure, at)?;
    let end = at.checked_add(name.len().checked_add(1)?.next_multiple_of(4))?;
    Some((name, end))
}

/// The property at `at` (after its tag): its name, its value and where the next token starts.
fn prop_at<'a>(
    structure: &'a [u8],
    strings: &'a [u8],
    at: usize,
) -> Option<(&'a str, &'a [u8], usize)> {
    let len = be32(structure, at)? as usize;
    let start = at.checked_add(8)?;
    let value = structure.get(start..start.checked_add(len)?)?;
    let pname = cstr(strings, be32(structure, at.checked_add(4)?)? as usize)?;
    Some((pname, value, start.checked_add(len.next_multiple_of(4))?))
}

/// The nodes of a [`Fdt`] in order ([`Fdt::nodes`]).
pub struct Nodes<'a> {
    fdt: Fdt<'a>,
    at: usize,
    depth: usize,
    names: [&'a str; MAX_DEPTH],
    /// Per open node, the cell counts its children use (its own `#address-cells` and `#size-cells` once read; the specification's defaults before).
    cells: [(u32, u32); MAX_DEPTH],
    done: bool,
}

impl<'a> Iterator for Nodes<'a> {
    type Item = Node<'a>;

    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (user space's device manager and the host tests read a tree with the cursor; the kernel's boot collects with `walk`)
    fn next(&mut self) -> Option<Node<'a>> {
        while !self.done {
            let Some((tag, after)) = token(self.fdt.structure, self.at) else {
                self.done = true;
                break;
            };
            match tag {
                1 => {
                    let Some((name, end)) = name_at(self.fdt.structure, after) else {
                        self.done = true;
                        break;
                    };
                    let depth = self.depth;
                    let (Some(slot), Some(own)) =
                        (self.names.get_mut(depth), self.cells.get_mut(depth))
                    else {
                        self.done = true;
                        break;
                    };
                    *slot = name;
                    *own = (2, 1);
                    // (the root's cell counts are the specification's defaults; any other node's are its parent's `#address-cells` and `#size-cells`)
                    let (addr_cells, size_cells) = depth
                        .checked_sub(1)
                        .and_then(|p| self.cells.get(p))
                        .copied()
                        .unwrap_or((2, 1));
                    self.depth = depth.saturating_add(1);
                    self.at = end;
                    return Some(Node {
                        fdt: self.fdt,
                        names: self.names,
                        depth,
                        body: end,
                        addr_cells,
                        size_cells,
                    });
                }
                2 => {
                    self.depth = self.depth.saturating_sub(1);
                    self.at = after;
                }
                3 => {
                    let Some((pname, value, end)) =
                        prop_at(self.fdt.structure, self.fdt.strings, after)
                    else {
                        self.done = true;
                        break;
                    };
                    // a node's own cell counts apply to its children
                    if pname == "#address-cells" || pname == "#size-cells" {
                        if let (Some(v), Some(top)) = (
                            be32(value, 0),
                            self.depth
                                .checked_sub(1)
                                .and_then(|d| self.cells.get_mut(d)),
                        ) {
                            if pname == "#address-cells" {
                                top.0 = v;
                            } else {
                                top.1 = v;
                            }
                        }
                    }
                    self.at = end;
                }
                4 => self.at = after,
                _ => self.done = true, // (9, the end, or what `Fdt::new` would have refused)
            }
        }
        None
    }
}

/// One node of a [`Fdt`]: its names and cell counts are copied out (about 300 bytes); its properties are read from the blob as asked.
#[derive(Clone)]
pub struct Node<'a> {
    fdt: Fdt<'a>,
    /// The names of the open nodes at the time it opened: the first `depth` are the path's (the root's, empty, is not one of them).
    names: [&'a str; MAX_DEPTH],
    depth: usize,
    /// Where the node's own tokens start in the structure block (after its name).
    body: usize,
    addr_cells: u32,
    size_cells: u32,
}

impl<'a> Node<'a> {
    /// The node's own properties, in the order the blob has them (those of its children are not its).
    pub fn props(&self) -> Props<'a> {
        Props {
            fdt: self.fdt,
            at: self.body,
            depth: 0,
        }
    }
}

impl TreeNode for Node<'_> {
    fn depth(&self) -> usize {
        self.depth
    }
    fn name(&self, i: usize) -> Option<&str> {
        // (`names[0]` is the root's empty name: the path's first name is `names[1]`)
        if i >= self.depth {
            return None;
        }
        self.names.get(i.checked_add(1)?).copied()
    }
    fn prop(&self, name: &str) -> Option<&[u8]> {
        // (the borrow is the blob's, not the node's)
        self.props().find(|&(n, _)| n == name).map(|(_, v)| v)
    }
    fn addr_cells(&self) -> u32 {
        self.addr_cells
    }
    fn size_cells(&self) -> u32 {
        self.size_cells
    }
}

impl core::fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Node")
            .field("path", &format_args!("{}", self.display_path()))
            .field("addr_cells", &self.addr_cells)
            .field("size_cells", &self.size_cells)
            .finish()
    }
}

/// The properties of one node ([`Node::props`]): `(name, value)` pairs borrowed from the blob.
pub struct Props<'a> {
    fdt: Fdt<'a>,
    at: usize,
    /// How many child nodes are open: only the properties at depth 0 are the node's.
    depth: usize,
}

impl<'a> Iterator for Props<'a> {
    type Item = (&'a str, &'a [u8]);

    fn next(&mut self) -> Option<(&'a str, &'a [u8])> {
        loop {
            let (tag, after) = token(self.fdt.structure, self.at)?;
            match tag {
                1 => {
                    let (_, end) = name_at(self.fdt.structure, after)?;
                    self.depth = self.depth.checked_add(1)?;
                    self.at = end;
                }
                2 => {
                    if self.depth == 0 {
                        return None;
                    }
                    self.depth = self.depth.saturating_sub(1);
                    self.at = after;
                }
                3 => {
                    let (name, value, end) = prop_at(self.fdt.structure, self.fdt.strings, after)?;
                    self.at = end;
                    if self.depth == 0 {
                        return Some((name, value));
                    }
                }
                4 => self.at = after,
                _ => return None,
            }
        }
    }
}

// ---- what the readers of a tree share ----

/// A node's phandle (`linux,phandle` is the older spelling of the same property).
pub fn phandle(n: &impl TreeNode) -> Option<u32> {
    n.cells("phandle")
        .first()
        .or_else(|| n.cells("linux,phandle").first())
}

/// A node that is disabled (`status` other than `okay`) is not in use: firmware marks the devices it owns that way.
pub fn disabled(n: &impl TreeNode) -> bool {
    n.prop("status").is_some_and(|v| {
        let s = v.split(|&b| b == 0).next().unwrap_or(&[]);
        s != b"okay" && s != b"ok"
    })
}

/// The first cell of a property of `n` or, failing that, of the nearest ancestor that has it (how `interrupt-parent` is inherited).
pub fn inherited<T: Tree>(tree: &T, n: &impl TreeNode, name: &str) -> Option<u32> {
    if let Some(v) = n.cells(name).first() {
        return Some(v);
    }
    for depth in (0..n.depth()).rev() {
        let ancestor = tree.ancestor(n, depth)?;
        if let Some(v) = ancestor.cells(name).first() {
            return Some(v);
        }
        // an interrupt controller or an interrupt nexus above the device is its own interrupt domain: the root's parent is not the device's
        if ancestor.prop("interrupt-controller").is_some()
            || ancestor.prop("interrupt-map").is_some()
        {
            return None;
        }
    }
    None
}

/// Does every ancestor of `n` below the root pass addresses through unchanged (a `ranges` property that is empty)? A bus with translating `ranges`, or
/// none, makes the child's `reg` a bus-local address, not a physical one: such a node is refused rather than translated.
pub fn physical<T: Tree>(n: &impl TreeNode, tree: &T) -> bool {
    (1..n.depth()).rev().all(|depth| {
        matches!(
            tree.ancestor(n, depth).as_ref().map(|p| p.prop("ranges")),
            Some(Some([]))
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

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
    fn the_cursor_reads_the_tree_in_place() {
        let t = tree(&[b"sifive,plic-1.0.0", b"riscv,plic0"]);
        let fdt = Fdt::new(&t).unwrap();
        let mut it = fdt.nodes();
        assert_eq!(it.next().map(|n| n.path_is("/")), Some(true));
        assert_eq!(it.next().map(|n| n.path_is("/plic")), Some(true));
        assert!(it.next().is_none());
        let plic = fdt.find("/plic").unwrap();
        assert!(plic.is_compatible("riscv,plic0") && plic.is_compatible("sifive,plic-1.0.0"));
        assert!(!plic.is_compatible("riscv,aplic"));
        assert_eq!(plic.props().count(), 1);
        assert!(fdt.find("/nope").is_none());
        assert_eq!(
            fdt.find("/").unwrap().props().count(),
            0,
            "a child's properties are not the root's"
        );
        assert!(!plic.path_is("/plic/") && !plic.path_is("plic") && !plic.path_is("/"));
    }

    #[test]
    fn a_tree_the_walk_refuses_is_not_a_cursor() {
        let t = tree(&[b"riscv,plic0"]);
        for n in 0..t.len() {
            if let Ok(fdt) = Fdt::new(&t[..n]) {
                assert!(fdt.nodes().count() <= 2);
            }
        }
        assert_eq!(Fdt::new(&[]).err(), Some(FdtError::BadHeader));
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
