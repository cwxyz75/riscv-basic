//! Page tables, generic over a [`PageTableFormat`] (Sv39 is the one implementation in the kernel), as pure logic over a [`PhysMem`] (the contents of physical
//! frames) and the frame database. The kernel's `PhysMem` is the direct map; the
//! tests' is a fake. Tables are made of ordinary frames from [`FrameDb`].
//!
//! The table never touches the reference counts of the *leaf* frames it maps:
//! that is the caller's business (see `aspace`). It does own its table frames and
//! frees a table as soon as it is empty, so map/unmap sequences return every frame.

use crate::frame::{Pfn, PAGE_SIZE};
use crate::Mm;

/// Access to the contents of physical memory, by physical address.
pub trait PhysMem {
    fn read_u64(&self, pa: u64) -> u64;
    fn write_u64(&mut self, pa: u64, value: u64);
    /// Copy bytes out of physical memory (any alignment). Whole aligned words go at once.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: pa is a frame address the caller got from the frame database; i < out.len() and the 8-byte arm checks out.len() - i >= 8 first
    fn read_bytes(&self, pa: u64, out: &mut [u8]) {
        let mut i = 0;
        while i < out.len() {
            let a = pa + i as u64;
            if a & 7 == 0 && out.len() - i >= 8 {
                out[i..i + 8].copy_from_slice(&self.read_u64(a).to_le_bytes());
                i += 8;
            } else {
                out[i] = (self.read_u64(a & !7) >> ((a & 7) * 8)) as u8;
                i += 1;
            }
        }
    }
    /// Copy bytes into physical memory (any alignment). Whole aligned words go at once.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `read_bytes`: i < data.len() and the 8-byte arm checks the room first
    fn write_bytes(&mut self, pa: u64, data: &[u8]) {
        let mut i = 0;
        while i < data.len() {
            let a = pa + i as u64;
            if a & 7 == 0 && data.len() - i >= 8 {
                let mut w = [0u8; 8];
                w.copy_from_slice(&data[i..i + 8]);
                self.write_u64(a, u64::from_le_bytes(w));
                i += 8;
            } else {
                let shift = (a & 7) * 8;
                let word = self.read_u64(a & !7);
                self.write_u64(
                    a & !7,
                    (word & !(0xff << shift)) | (u64::from(data[i]) << shift),
                );
                i += 1;
            }
        }
    }
    /// Fill a frame with zeros.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: word < 512 and pfn is a frame of the table
    fn zero_frame(&mut self, pfn: Pfn) {
        for word in 0..PAGE_SIZE / 8 {
            self.write_u64((pfn << 12) + word * 8, 0);
        }
    }
}

/// Permissions of a mapping. `user` is the U bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perms {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    pub user: bool,
}

impl Perms {
    pub const R: Perms = Perms {
        read: true,
        write: false,
        exec: false,
        user: false,
    };
    pub const RW: Perms = Perms {
        read: true,
        write: true,
        exec: false,
        user: false,
    };
    pub const RX: Perms = Perms {
        read: true,
        write: false,
        exec: true,
        user: false,
    };
    pub const X: Perms = Perms {
        read: false,
        write: false,
        exec: true,
        user: false,
    };

    /// No access at all (T306, NT's `PAGE_NOACCESS`): a region may have it (a guard page), a page-table entry never does (an entry with R, W and X
    /// clear and V set is a pointer to the next level on RISC-V, so a page of such a region has no valid entry). A user region's, as every region's
    /// permissions are, so that it compares equal to what `process_map` makes of no permission bits.
    pub const NONE: Perms = Perms {
        read: false,
        write: false,
        exec: false,
        user: true,
    };

    pub const fn user(self) -> Perms {
        Perms { user: true, ..self }
    }

    /// Does this allow no access at all (read, write and execute all clear)?
    pub const fn is_none(self) -> bool {
        !self.read && !self.write && !self.exec
    }

    /// The check of a region's permissions (T306): no access at all is allowed (a guard page), anything else must be valid for an entry
    /// (`validate`: never write with execute, M2).
    pub fn validate_region(self) -> Result<(), MapError> {
        if self.is_none() {
            Ok(())
        } else {
            self.validate()
        }
    }

    /// W^X (INVARIANTS.md M2) and the hardware's reserved combinations.
    pub fn validate(self) -> Result<(), MapError> {
        if self.write && self.exec {
            Err(MapError::WriteExec)
        } else if !(self.read || self.exec) {
            // No access at all, or write without read (reserved in the PTE).
            Err(MapError::BadPerms)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    Misaligned,
    NonCanonical,
    WriteExec,
    BadPerms,
    AlreadyMapped,
    /// A huge page is in the way (the early kernel mappings are 1 GiB leaves).
    HugeConflict,
    NoMemory,
    /// `map_large` was asked for a level the format does not have.
    BadLevel,
}

/// What a virtual address translates to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Translation {
    pub pfn: Pfn,
    pub perms: Perms,
    /// The leaf's accessed flag (T321): clear for a leaf the aging pass has taken it from, so that the next access takes a fault (Svade). A format
    /// with no such flag always says true.
    pub accessed: bool,
}

/// What [`PageTable::frames_in_range`] finds: table frames below the root, and the frames the leaves map.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeFrames {
    pub tables: u64,
    pub pages: u64,
}

impl RangeFrames {
    /// Both kinds: the frames the window holds.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: both are frame counts of one table, far below 2^63
    pub fn total(&self) -> u64 {
        self.tables + self.pages
    }
}

/// What differs between page-table formats (AR1c, KERNEL-V1-SPEC 2.6): the entry encoding, the number of levels, which entries
/// are leaves, and which addresses are valid. Tables are 4 KiB frames of 512 eight-byte entries, 9 index bits per level, in every
/// format here; the top half of the root table (entries 256 and up) is the kernel's.
pub trait PageTableFormat {
    /// Levels of the walk (3 for Sv39: levels 2, 1, 0; leaves above level 0 are huge pages).
    const LEVELS: u32;
    /// Is this entry present?
    fn is_valid(pte: u64) -> bool;
    /// Is a valid entry at `level` a leaf (a mapping) and not a pointer to the next table?
    fn is_leaf(pte: u64, level: u32) -> bool;
    /// The frame a valid entry names (a table or a leaf's first frame).
    fn pfn_of(pte: u64) -> Pfn;
    /// An entry pointing at the next-level table in frame `pfn`.
    fn table_entry(pfn: Pfn) -> u64;
    /// A level-0 leaf mapping frame `pfn` with `perms` (already validated).
    fn leaf_entry(pfn: Pfn, perms: Perms) -> u64;
    /// A leaf above level 0 (a large page: `level` 1 is 2 MiB, 2 is 1 GiB) mapping the frames from `pfn` on, which must be aligned to
    /// the level's span. In Sv39 it is the same entry as a level-0 leaf; other formats mark blocks differently.
    fn block_entry(pfn: Pfn, perms: Perms, level: u32) -> u64;
    /// The permissions a leaf entry grants.
    fn perms_of(pte: u64) -> Perms;
    /// Is the accessed flag of this leaf entry set (T321)? A format with no such flag reports true, so that nothing is ever aged in it.
    fn is_accessed(_pte: u64) -> bool {
        true
    }
    /// The leaf entry `pte` with its accessed flag set or cleared (T321: the aging pass clears it, under Svade the next access faults and the
    /// kernel sets it). A format with no such flag returns the entry as it is.
    fn with_accessed(pte: u64, _accessed: bool) -> u64 {
        pte
    }
    /// Is `va` an address this format can map (sign-extended from its top bit)?
    fn is_canonical(va: u64) -> bool;
    /// The full virtual address of a walked address whose bits above the format's range are not yet filled in.
    fn extend(va: u64) -> u64;
}

/// The Sv39 format (RISC-V): three levels, 39-bit sign-extended addresses.
#[derive(Debug, Clone, Copy)]
pub struct Sv39;

const V: u64 = 1 << 0;
const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;
const U: u64 = 1 << 4;
const A: u64 = 1 << 6;
const D: u64 = 1 << 7;

impl PageTableFormat for Sv39 {
    const LEVELS: u32 = 3;
    fn is_valid(pte: u64) -> bool {
        pte & V != 0
    }
    fn is_leaf(pte: u64, _level: u32) -> bool {
        pte & (R | W | X) != 0
    }
    fn pfn_of(pte: u64) -> Pfn {
        (pte >> 10) & ((1 << 44) - 1)
    }
    fn table_entry(pfn: Pfn) -> u64 {
        (pfn << 10) | V
    }
    fn leaf_entry(pfn: Pfn, perms: Perms) -> u64 {
        let mut pte = (pfn << 10) | V | A | D;
        if perms.read {
            pte |= R;
        }
        if perms.write {
            pte |= W;
        }
        if perms.exec {
            pte |= X;
        }
        if perms.user {
            pte |= U;
        }
        pte
    }
    fn block_entry(pfn: Pfn, perms: Perms, _level: u32) -> u64 {
        Self::leaf_entry(pfn, perms)
    }
    fn perms_of(pte: u64) -> Perms {
        Perms {
            read: pte & R != 0,
            write: pte & W != 0,
            exec: pte & X != 0,
            user: pte & U != 0,
        }
    }
    fn is_accessed(pte: u64) -> bool {
        pte & A != 0
    }
    fn with_accessed(pte: u64, accessed: bool) -> u64 {
        if accessed {
            pte | A
        } else {
            pte & !A
        }
    }
    /// Sv39 virtual addresses are 39 bits, sign-extended.
    fn is_canonical(va: u64) -> bool {
        let top = (va as i64) >> 38;
        top == 0 || top == -1
    }
    fn extend(va: u64) -> u64 {
        if va & (1 << 38) != 0 {
            va | 0xffff_ff80_0000_0000
        } else {
            va
        }
    }
}

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the shift is below 64 (level <= 3) and the mask keeps the index below 512
fn index(va: u64, level: u32) -> u64 {
    (va >> (12 + 9 * level)) & 0x1ff
}

/// The deepest walk any format here has.
const MAX_LEVELS: usize = 4;

/// The end of the chain of frames `build_tables_by` takes first (a frame number no frame has).
const CHAIN_END: Pfn = Pfn::MAX;

/// A page-table root. Holds no references: pass the same `Mm` each time.
#[derive(Debug)]
pub struct PageTable<F: PageTableFormat = Sv39> {
    root: Pfn,
    _format: core::marker::PhantomData<F>,
}

impl PageTable<Sv39> {
    /// A fresh, empty Sv39 table (one frame for the root).
    pub fn new<M: PhysMem>(mm: &mut Mm<M>) -> Option<PageTable> {
        PageTable::create(mm)
    }

    /// A fresh Sv39 table for a user process, sharing the kernel's upper half (see `create_with_kernel_half`).
    pub fn new_with_kernel_half<M: PhysMem>(
        mm: &mut Mm<M>,
        kernel: &PageTable,
    ) -> Option<PageTable> {
        PageTable::create_with_kernel_half(mm, kernel)
    }

    /// Wrap an existing Sv39 root (the kernel's boot table). Do not `destroy` it.
    pub fn from_root(root: Pfn) -> PageTable {
        PageTable::wrap_root(root)
    }
}

impl<F: PageTableFormat> PageTable<F> {
    /// A table that is nothing: no root frame (frame 0), never installed and never walked. The placeholder of a pooled address-space cell (KT9, T177: the
    /// cell is allocated at boot and armed with a real table when a process is made).
    pub const fn vacant() -> PageTable<F> {
        PageTable {
            root: 0,
            _format: core::marker::PhantomData,
        }
    }

    /// A fresh, empty table (one frame for the root).
    pub fn create<M: PhysMem>(mm: &mut Mm<M>) -> Option<PageTable<F>> {
        let root = mm.db.alloc()?;
        mm.mem.zero_frame(root);
        Some(PageTable {
            root,
            _format: core::marker::PhantomData,
        })
    }

    /// A fresh table for a user process: empty in the lower half, and sharing the
    /// kernel's upper half (top-level entries 256..512 are copied, so every process sees
    /// the same kernel mappings; OD41). Free it with `destroy_user`, never `destroy`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < 512 table slots, and the roots are frames of the table
    pub fn create_with_kernel_half<M: PhysMem>(
        mm: &mut Mm<M>,
        kernel: &PageTable<F>,
    ) -> Option<PageTable<F>> {
        let table = PageTable::create(mm)?;
        for i in 256..512u64 {
            let pte = mm.mem.read_u64((kernel.root << 12) + i * 8);
            mm.mem.write_u64((table.root << 12) + i * 8, pte);
        }
        Some(table)
    }

    /// Wrap an existing root (the kernel's boot table). Do not `destroy` it.
    pub fn wrap_root(root: Pfn) -> PageTable<F> {
        PageTable {
            root,
            _format: core::marker::PhantomData,
        }
    }

    /// Free the root and every table of the lower (user) half. The shared kernel half is
    /// not touched. The user leaves must already be unmapped.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < 256 slots of the root table, and the root is a frame of the table
    pub fn destroy_user<M: PhysMem>(self, mm: &mut Mm<M>) {
        #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0
        fn walk<F: PageTableFormat, M: PhysMem>(mm: &mut Mm<M>, table: Pfn, level: u32) {
            if level > 0 {
                for i in 0..512 {
                    let pte = mm.mem.read_u64((table << 12) + i * 8);
                    if F::is_valid(pte) && !F::is_leaf(pte, level) {
                        walk::<F, M>(mm, F::pfn_of(pte), level - 1);
                    }
                }
            }
            let _ = mm.db.dec(table);
        }
        for i in 0..256u64 {
            let top = F::LEVELS - 1;
            let pte = mm.mem.read_u64((self.root << 12) + i * 8);
            if F::is_valid(pte) && !F::is_leaf(pte, top) {
                walk::<F, M>(mm, F::pfn_of(pte), top - 1);
            }
        }
        let _ = mm.db.dec(self.root);
    }

    /// Free up to `budget` tables of the lower (user) half, deepest first, clearing the entries that led to them, and say whether none is left (the
    /// root stays: `destroy_user` frees it, and anything left, in a short last step). For a table whose user leaves are all unmapped already: a
    /// dying process's teardown runs it in slices so that no section is proportional to the tables it built (T297, X4).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0; the budget is checked before it is spent
    pub fn free_user_tables_step<M: PhysMem>(&mut self, mm: &mut Mm<M>, budget: u64) -> bool {
        // Frees what is below `table` (at `level`) while the budget lasts; whether nothing valid is left below it.
        fn below<F: PageTableFormat, M: PhysMem>(
            mm: &mut Mm<M>,
            table: Pfn,
            level: u32,
            slots: u64,
            budget: &mut u64,
        ) -> bool {
            if level == 0 {
                return true;
            }
            for i in 0..slots {
                let slot = (table << 12) + i * 8;
                let pte = mm.mem.read_u64(slot);
                if !F::is_valid(pte) || F::is_leaf(pte, level) {
                    continue;
                }
                let child = F::pfn_of(pte);
                if !below::<F, M>(mm, child, level - 1, 512, budget) {
                    return false;
                }
                if *budget == 0 {
                    return false;
                }
                *budget -= 1;
                mm.mem.write_u64(slot, 0);
                let _ = mm.db.dec(child);
            }
            true
        }
        let mut left = budget;
        below::<F, M>(mm, self.root, F::LEVELS - 1, 256, &mut left)
    }

    pub fn root(&self) -> Pfn {
        self.root
    }

    /// Map the page at `va` to frame `pfn`. Allocates intermediate tables as needed;
    /// if it cannot, nothing changes.
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: the slot is a table frame plus index * 8 with index < 512; level decreases only while above 0; the fresh frame was reserved by the free-count check at the top
    pub fn map<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pfn: Pfn,
        perms: Perms,
    ) -> Result<(), MapError> {
        if !va.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::Misaligned);
        }
        if !F::is_canonical(va) {
            return Err(MapError::NonCanonical);
        }
        perms.validate()?;
        // Walk down, remembering where the path stops.
        let mut table = self.root;
        let mut level = F::LEVELS - 1;
        loop {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                break;
            }
            if F::is_leaf(pte, level) {
                return Err(if level == 0 {
                    MapError::AlreadyMapped
                } else {
                    MapError::HugeConflict
                });
            }
            if level == 0 {
                // A non-leaf entry at level 0 is malformed; treat the slot as taken.
                return Err(MapError::AlreadyMapped);
            }
            table = F::pfn_of(pte);
            level -= 1;
        }
        // `level` tables are missing below `table`: levels `level` down to 1 need new frames.
        let missing = level as usize;
        // (the free count only when a table is missing: it is a take of the leaf's lock, and a map into tables that exist needs none, KT5)
        if missing > 0 && mm.db.free_count() < missing {
            return Err(MapError::NoMemory);
        }
        while level > 0 {
            let fresh = mm.db.alloc().expect("free count was checked");
            mm.mem.zero_frame(fresh);
            let slot = (table << 12) + index(va, level) * 8;
            mm.mem.write_u64(slot, F::table_entry(fresh));
            table = fresh;
            level -= 1;
        }
        let slot = (table << 12) + index(va, 0) * 8;
        mm.mem.write_u64(slot, F::leaf_entry(pfn, perms));
        Ok(())
    }

    /// Map a large page: `level` 1 (2 MiB) or 2 (1 GiB) in Sv39, `va` and `pfn` aligned to its span. The kernel's own (the direct map) and, since T318,
    /// a user mapping of a LARGE VMO at level 1 (`AddressSpace::fault_map`: a user leaf may be a block, and `unmap_keep_leaf` and `protect_leaf` take it
    /// off or change it whole). Allocates the tables above it as needed; if it cannot, nothing changes. A table or a leaf already in
    /// the slot is refused (`HugeConflict` for a table with smaller pages under it, `AlreadyMapped` for a leaf). Level 0 is `map`.
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: the slot is a table frame plus index * 8 with index < 512; level stays between the leaf level and the top level; the fresh frames were reserved by the free-count check
    pub fn map_large<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pfn: Pfn,
        level: u32,
        perms: Perms,
    ) -> Result<(), MapError> {
        if level == 0 {
            return self.map(mm, va, pfn, perms);
        }
        if level >= F::LEVELS {
            return Err(MapError::BadLevel);
        }
        let span_pages = 1u64 << (9 * level);
        if !va.is_multiple_of(PAGE_SIZE * span_pages) || !pfn.is_multiple_of(span_pages) {
            return Err(MapError::Misaligned);
        }
        if !F::is_canonical(va) {
            return Err(MapError::NonCanonical);
        }
        perms.validate()?;
        if perms.user && level != 1 {
            return Err(MapError::BadPerms); // (a user mapping's large page is 2 MiB: a gigabyte is the kernel's, T318)
        }
        let mut table = self.root;
        let mut l = F::LEVELS - 1;
        loop {
            let pte = mm.mem.read_u64((table << 12) + index(va, l) * 8);
            if l == level {
                if F::is_valid(pte) {
                    return Err(if F::is_leaf(pte, l) {
                        MapError::AlreadyMapped
                    } else {
                        MapError::HugeConflict
                    });
                }
                break;
            }
            if !F::is_valid(pte) {
                break;
            }
            if F::is_leaf(pte, l) {
                return Err(MapError::HugeConflict);
            }
            table = F::pfn_of(pte);
            l -= 1;
        }
        // tables for levels `l` down to `level + 1` are missing below `table`
        if l > level && mm.db.free_count() < (l - level) as usize {
            return Err(MapError::NoMemory);
        }
        while l > level {
            let fresh = mm.db.alloc().expect("free count was checked");
            mm.mem.zero_frame(fresh);
            mm.mem
                .write_u64((table << 12) + index(va, l) * 8, F::table_entry(fresh));
            table = fresh;
            l -= 1;
        }
        mm.mem.write_u64(
            (table << 12) + index(va, level) * 8,
            F::block_entry(pfn, perms, level),
        );
        Ok(())
    }

    /// Unmap the page at `va`, returning what it mapped. Tables left empty are freed.
    /// **The caller must flush the TLB before any frame freed here is
    /// reused**: this crate has no notion of TLBs.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: level is below LEVELS (at most 4) and the path array has MAX_LEVELS entries; indices are below 512
    pub fn unmap<M: PhysMem>(&mut self, mm: &mut Mm<M>, va: u64) -> Option<(Pfn, Perms)> {
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let top = F::LEVELS - 1;
        // path[i] = (table frame, slot address) for level top - i
        let mut path: [(Pfn, u64); MAX_LEVELS] = [(0, 0); MAX_LEVELS];
        let mut table = self.root;
        for level in (0..=top).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            path[(top - level) as usize] = (table, slot);
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                if level != 0 {
                    return None; // a huge page is not ours to unmap one 4 KiB page at a time
                }
                mm.mem.write_u64(slot, 0);
                let result = (F::pfn_of(pte), F::perms_of(pte));
                // Free tables that became empty, bottom up, never the root.
                for up in (1..=top as usize).rev() {
                    let (frame, _) = path[up];
                    let empty =
                        (0..512).all(|i| !F::is_valid(mm.mem.read_u64((frame << 12) + i * 8)));
                    if !empty {
                        break;
                    }
                    let (_, parent_slot) = path[up - 1];
                    mm.mem.write_u64(parent_slot, 0);
                    let _ = mm.db.dec(frame);
                }
                return Some(result);
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// `unmap`, but a table left empty stays: the caller (an address space) holds the tables of its regions for as long as the regions are there, so that
    /// a touch never needs a frame for one (T297, OD192); `prune_tables` gives them back when the region goes.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `unmap`
    pub fn unmap_keep<M: PhysMem>(&mut self, mm: &mut Mm<M>, va: u64) -> Option<(Pfn, Perms)> {
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                if level != 0 {
                    return None; // a huge page is not ours to unmap one 4 KiB page at a time
                }
                mm.mem.write_u64(slot, 0);
                return Some((F::pfn_of(pte), F::perms_of(pte)));
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// Take off the leaf that covers `va` at whatever level it is (a 4 KiB page, or a block a LARGE mapping made, T318): the frame the leaf names (the
    /// block's first), its permissions and its level; the tables stay. `va` may be any address of the leaf. `None` when nothing is mapped there.
    /// The caller drops a reference on each of the `1 << (9 * level)` frames and notes the leaf's first address in its batch (`leaf_base`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot is a table frame plus index * 8 with index < 512; level decreases only while above 0
    pub fn unmap_keep_leaf<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
    ) -> Option<(Pfn, Perms, u32)> {
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                mm.mem.write_u64(slot, 0);
                return Some((F::pfn_of(pte), F::perms_of(pte), level));
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// `protect` for the leaf that covers `va` at whatever level (T318): the permissions change in place, the frames stay. Returns the old
    /// permissions and the leaf's level, or `None` if nothing is mapped there.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `unmap_keep_leaf`
    pub fn protect_leaf<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        perms: Perms,
    ) -> Option<(Perms, u32)> {
        if perms.validate().is_err() {
            debug_assert!(false, "protect to permissions no entry can hold: {perms:?}");
            return None;
        }
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                let entry = if level == 0 {
                    F::leaf_entry(F::pfn_of(pte), perms)
                } else {
                    F::block_entry(F::pfn_of(pte), perms, level)
                };
                mm.mem.write_u64(slot, entry);
                return Some((F::perms_of(pte), level));
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// Set or clear the accessed flag of the leaf that covers `va` at whatever level, in place (T321: the aging pass clears it, the fault an access then takes
    /// sets it; NT's working-set aging clears the PTE's accessed bit the same way). The frame and the permissions stay. Returns the leaf's level and whether
    /// the flag was set before, or `None` when nothing is mapped there. **A clear is a downgrade: the caller has every hart drop what it cached
    /// (`unmapbatch::Change::Downgrade`), or a cached entry with the flag set goes on being used.** A set needs no flush by itself: the fault that sets it
    /// flushes the page it served (a cached entry with the flag clear faults again until it is dropped).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `unmap_keep_leaf`
    pub fn set_leaf_accessed<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        accessed: bool,
    ) -> Option<(u32, bool)> {
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                let was = F::is_accessed(pte);
                if was != accessed {
                    mm.mem.write_u64(slot, F::with_accessed(pte, accessed));
                }
                return Some((level, was));
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// The level of the leaf that covers `va`, `None` if none does (0 for a 4 KiB page, 1 for 2 MiB).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `unmap_keep_leaf`
    pub fn leaf_level<M: PhysMem>(&self, mm: &Mm<M>, va: u64) -> Option<u32> {
        if !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let pte = mm.mem.read_u64((table << 12) + index(va, level) * 8);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                return Some(level);
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// The first address of the leaf of `level` that covers `va`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: level < 4, so the shift is at most 48
    pub const fn leaf_base(va: u64, level: u32) -> u64 {
        va & !((PAGE_SIZE << (9 * level)) - 1)
    }

    /// The level of the first entry on `va`'s walk that is not valid: the tables below it (that many, one per level) are missing. 0 when the walk reaches
    /// the level-0 table, or a leaf is in the way (nothing to build: a map there fails by itself).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot is a table frame plus index * 8 with index < 512; the level decreases only while above 0
    fn missing_below<M: PhysMem>(&self, mm: &Mm<M>, va: u64) -> u32 {
        let mut table = self.root;
        let mut level = F::LEVELS - 1;
        loop {
            let pte = mm.mem.read_u64((table << 12) + index(va, level) * 8);
            if !F::is_valid(pte) {
                return level;
            }
            if F::is_leaf(pte, level) || level == 0 {
                return 0;
            }
            table = F::pfn_of(pte);
            level -= 1;
        }
    }

    /// The bytes one table of `level` spans.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: level < 4, so the shift is at most 48
    fn table_span(level: u32) -> u64 {
        PAGE_SIZE << (9 * (level + 1))
    }

    /// How many table frames mapping the pages `[va, va + pages)` would have to build: the tables the walk of each page needs that are not there,
    /// each counted once (T297: a region's tables are charged exactly and built when it is mapped).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the range was checked against the address space; levels are below MAX_LEVELS
    pub fn tables_missing<M: PhysMem>(&self, mm: &Mm<M>, va: u64, pages: u64) -> u64 {
        self.tables_missing_by(mm, va, pages, &|_| false)
    }

    /// `tables_missing` where the 2 MiB slots `leaf_slot` names (it is given a slot's first address) are mapped by block leaves of level 1, which need
    /// the tables above the level-0 table and not that one (T318: a LARGE mapping's pages are reached through level-1 leaves).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `tables_missing`
    pub fn tables_missing_by<M: PhysMem>(
        &self,
        mm: &Mm<M>,
        va: u64,
        pages: u64,
        leaf_slot: &dyn Fn(u64) -> bool,
    ) -> u64 {
        let end = va.saturating_add(pages.saturating_mul(PAGE_SIZE));
        let mut counted = [u64::MAX; MAX_LEVELS];
        let mut n = 0u64;
        let mut block = va & !(Self::table_span(0) - 1);
        while block < end {
            let missing = self.missing_below(mm, block.max(va));
            // (a block leaf's slot has no level-0 table: the walk stops at level 1)
            let lowest = u32::from(leaf_slot(block));
            for level in lowest..missing {
                let base = block & !(Self::table_span(level) - 1);
                if counted[level as usize] != base {
                    counted[level as usize] = base;
                    n += 1;
                }
            }
            block = block.saturating_add(Self::table_span(0));
            if block == 0 {
                break;
            }
        }
        n
    }

    /// Build every table the pages `[va, va + pages)` need (`tables_missing` of them), all or nothing: `NoMemory` (nothing changed) when the frames are
    /// not there. Returns how many it built.
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: as `map`; the frames were counted against the free count first
    pub fn build_tables<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pages: u64,
    ) -> Result<u64, MapError> {
        self.build_tables_by(mm, va, pages, &|_| false)
    }

    /// The tables `[va, va + pages)` need, and the frames for them taken first (AVR6: [`PageTable::take_chain`]): `NoMemory` with nothing changed.
    #[inline(never)]
    fn take_for<M: PhysMem>(
        &self,
        mm: &mut Mm<M>,
        va: u64,
        pages: u64,
        leaf_slot: &dyn Fn(u64) -> bool,
    ) -> Result<(u64, Pfn), MapError> {
        let want = self.tables_missing_by(mm, va, pages, leaf_slot);
        if want > 0 && (mm.db.free_count() as u64) < want {
            return Err(MapError::NoMemory);
        }
        // (negative control `fault-tables-count-then-expect`: no frames taken first, as before AVR6: each is taken as the walk needs it, and a refusal there is a panic)
        if cfg!(feature = "fault-tables-count-then-expect") {
            return Ok((want, CHAIN_END));
        }
        Ok((want, Self::take_chain(mm, want)?))
    }

    /// Take `want` frames, linked through their first word (zeroed when used) (the head returned; `CHAIN_END` ends it), all or nothing: the count `build_tables_by` made is the
    /// free count of the moment, and another hart takes frames between the count and the take, so a take that fails is `NoMemory` with nothing built, not a panic.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `taken < want`, a count of frames
    #[inline(never)]
    fn take_chain<M: PhysMem>(mm: &mut Mm<M>, want: u64) -> Result<Pfn, MapError> {
        let mut chain = CHAIN_END;
        let mut taken = 0u64;
        while taken < want {
            let Some(f) = mm.db.alloc() else {
                // (negative control `fault-tables-keep-chain`: the frames taken so far are not given back)
                while chain != CHAIN_END && !cfg!(feature = "fault-tables-keep-chain") {
                    let next = mm.mem.read_u64(chain << 12);
                    let _ = mm.db.dec(chain);
                    chain = next;
                }
                return Err(MapError::NoMemory);
            };
            mm.mem.write_u64(f << 12, chain);
            chain = f;
            taken += 1;
        }
        Ok(chain)
    }

    /// `build_tables` where the 2 MiB slots `leaf_slot` names are mapped by block leaves, which have no level-0 table (`tables_missing_by`).
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: as `build_tables`
    pub fn build_tables_by<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pages: u64,
        leaf_slot: &dyn Fn(u64) -> bool,
    ) -> Result<u64, MapError> {
        let (want, mut chain) = self.take_for(mm, va, pages, leaf_slot)?;
        let built = self.build_walks(mm, va, pages, leaf_slot, &mut chain, want);
        Ok(built)
    }

    /// The walks of `build_tables_by`, with the frames it took (`chain`).
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: as `build_tables`
    #[inline(never)]
    fn build_walks<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pages: u64,
        leaf_slot: &dyn Fn(u64) -> bool,
        chain: &mut Pfn,
        want: u64,
    ) -> u64 {
        let end = va.saturating_add(pages.saturating_mul(PAGE_SIZE));
        let mut built = 0u64;
        let mut block = va & !(Self::table_span(0) - 1);
        while block < end {
            let at = block.max(va);
            let mut table = self.root;
            let mut level = F::LEVELS - 1;
            let floor = u32::from(leaf_slot(block));
            loop {
                let slot = (table << 12) + index(at, level) * 8;
                let pte = mm.mem.read_u64(slot);
                if F::is_valid(pte) {
                    if F::is_leaf(pte, level) || level == 0 {
                        break;
                    }
                    table = F::pfn_of(pte);
                    level -= 1;
                    continue;
                }
                // (a block leaf's slot stops at level 1: the entry there is the leaf's, to be written by the fault)
                if level == floor {
                    break;
                }
                // (the next frame taken first; the count of tables missing was exact, so the chain is not empty: if it is, one is taken now, and none is a bug)
                let fresh = if *chain == CHAIN_END {
                    mm.db.alloc().expect("the tables missing were counted")
                } else {
                    let f = *chain;
                    *chain = mm.mem.read_u64(f << 12);
                    f
                };
                mm.mem.zero_frame(fresh);
                mm.mem.write_u64(slot, F::table_entry(fresh));
                built += 1;
                table = fresh;
                level -= 1;
            }
            block = block.saturating_add(Self::table_span(0));
            if block == 0 {
                break;
            }
        }
        // (frames taken and not used, if the count was high: given back, in a release build as in a debug one)
        let left = *chain != CHAIN_END;
        while *chain != CHAIN_END {
            let f = *chain;
            *chain = mm.mem.read_u64(f << 12);
            let _ = mm.db.dec(f);
        }
        debug_assert!(!left, "every frame taken was used");
        debug_assert_eq!(built, want, "the tables built are the tables counted");
        built
    }

    /// `prune_tables` for the walk of `at`: the tables on it that go, and the widest span among them. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `unmap`
    #[inline(never)]
    fn prune_walk<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        at: u64,
        keep: &dyn Fn(u64, u64) -> bool,
    ) -> (u64, u64) {
        let top = F::LEVELS - 1;
        let (mut freed, mut widest) = (0u64, 0u64);
        // frames[l] is the table of level l on the walk of `at` and slots[l] the slot above it that leads to it; `lowest` is the lowest level that has one
        let mut frames = [0 as Pfn; MAX_LEVELS];
        let mut slots = [0u64; MAX_LEVELS];
        frames[top as usize] = self.root;
        let mut lowest = top;
        for level in (1..=top).rev() {
            let slot = (frames[level as usize] << 12) + index(at, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) || F::is_leaf(pte, level) {
                break;
            }
            frames[(level - 1) as usize] = F::pfn_of(pte);
            slots[(level - 1) as usize] = slot;
            lowest = level - 1;
        }
        // (the root is never freed)
        for level in lowest..top {
            let table = frames[level as usize];
            let base = at & !(Self::table_span(level) - 1);
            if keep(base, base.saturating_add(Self::table_span(level))) {
                break;
            }
            let empty = (0..512).all(|i| !F::is_valid(mm.mem.read_u64((table << 12) + i * 8)));
            if !empty {
                break;
            }
            mm.mem.write_u64(slots[level as usize], 0);
            let _ = mm.db.dec(table);
            freed += 1;
            widest = widest.max(Self::table_span(level));
        }
        (freed, widest)
    }

    /// Free the tables on the walks of the pages `[va, va + pages)` that hold nothing and that `keep` does not want (`keep(lo, hi)`: does anything need
    /// the span `[lo, hi)` the table covers?), the lowest level first. Returns how many it freed, and the widest span of the tables it freed (0 if none: `table_span` of the highest level that went, so the
    /// tables gone cover more than the pages asked, T372). The leaves must be unmapped already.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `unmap`
    pub fn prune_tables<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        va: u64,
        pages: u64,
        keep: &dyn Fn(u64, u64) -> bool,
    ) -> (u64, u64) {
        let end = va.saturating_add(pages.saturating_mul(PAGE_SIZE));
        let mut freed = 0u64;
        let mut widest = 0u64;
        let mut block = va & !(Self::table_span(0) - 1);
        while block < end {
            let (n, span) = self.prune_walk(mm, block.max(va), keep);
            freed += n;
            widest = widest.max(span);
            block = block.saturating_add(Self::table_span(0));
            if block == 0 {
                break;
            }
        }
        (freed, widest)
    }

    /// Change the permissions of the 4 KiB leaf at `va` in place (the frame stays): returns the old permissions, or `None` if nothing is
    /// mapped there (or a huge page is: not ours to change one page at a time). The caller flushes the translations that a
    /// permission it took away may still be cached under, on every hart.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot is a table frame plus index * 8 with index < 512, as in `translate`
    pub fn protect<M: PhysMem>(&mut self, mm: &mut Mm<M>, va: u64, perms: Perms) -> Option<Perms> {
        // (T306: no access, or write without read, is not a leaf: an entry with R, W and X clear and V set is a pointer to the next level. A page
        // that may not be touched has no valid entry at all, `unmap_keep`; this never writes one)
        if perms.validate().is_err() {
            debug_assert!(false, "protect to permissions no entry can hold: {perms:?}");
            return None;
        }
        if !va.is_multiple_of(PAGE_SIZE) || !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let slot = (table << 12) + index(va, level) * 8;
            let pte = mm.mem.read_u64(slot);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                if level != 0 {
                    return None;
                }
                mm.mem.write_u64(slot, F::leaf_entry(F::pfn_of(pte), perms));
                return Some(F::perms_of(pte));
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// The first address at or after `va`, below `end`, that has a mapping (a page or a huge leaf), skipping every span whose table is absent
    /// (a 4 KiB page, 2 MiB or 1 GiB at a time, as far up as the first invalid entry): a walk over a mostly empty range costs what is
    /// mapped, not the length of the range. `None` when nothing is mapped in `[va, end)`, or when the walk reaches a non-canonical
    /// address (a range that spans the hole between the halves is walked one half at a time).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; the spans are 1 << (12 + 9 * level) with level < 4; the next start is computed with checked arithmetic
    pub fn next_mapped<M: PhysMem>(&self, mm: &Mm<M>, mut va: u64, end: u64) -> Option<u64> {
        while va < end {
            if !F::is_canonical(va) {
                return None;
            }
            let mut table = self.root;
            let mut skip = None;
            for level in (0..F::LEVELS).rev() {
                let pte = mm.mem.read_u64((table << 12) + index(va, level) * 8);
                if !F::is_valid(pte) {
                    skip = Some(PAGE_SIZE << (9 * level));
                    break;
                }
                if F::is_leaf(pte, level) {
                    return Some(va);
                }
                if level == 0 {
                    skip = Some(PAGE_SIZE);
                    break;
                }
                table = F::pfn_of(pte);
            }
            let span = skip?;
            va = (va / span).checked_add(1)?.checked_mul(span)?;
        }
        None
    }

    /// `next_mapped` with a budget: every step of the walk costs one from `scan`. `Err(va)` when the budget ran out before the answer: nothing is mapped
    /// in `[start, va)` and the walk resumes there.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `next_mapped`; the budget is decremented only above 0
    pub fn next_mapped_budgeted<M: PhysMem>(
        &self,
        mm: &Mm<M>,
        mut va: u64,
        end: u64,
        scan: &mut u64,
    ) -> Result<Option<u64>, u64> {
        while va < end {
            if !F::is_canonical(va) {
                return Ok(None);
            }
            if *scan == 0 {
                return Err(va);
            }
            *scan -= 1;
            let mut table = self.root;
            let mut skip = None;
            for level in (0..F::LEVELS).rev() {
                let pte = mm.mem.read_u64((table << 12) + index(va, level) * 8);
                if !F::is_valid(pte) {
                    skip = Some(PAGE_SIZE << (9 * level));
                    break;
                }
                if F::is_leaf(pte, level) {
                    return Ok(Some(va));
                }
                if level == 0 {
                    skip = Some(PAGE_SIZE);
                    break;
                }
                table = F::pfn_of(pte);
            }
            let Some(span) = skip else {
                return Ok(None);
            };
            let Some(next) = (va / span).checked_add(1).and_then(|k| k.checked_mul(span)) else {
                return Ok(None);
            };
            va = next;
        }
        Ok(None)
    }

    /// Translate `va` (any byte of a page). Huge leaves translate too.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; the span is 1 << (9 * level) with level < 4; a leaf's pfn plus an in-span page offset stays a frame number
    pub fn translate<M: PhysMem>(&self, mm: &Mm<M>, va: u64) -> Option<Translation> {
        if !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        for level in (0..F::LEVELS).rev() {
            let pte = mm.mem.read_u64((table << 12) + index(va, level) * 8);
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                // For a huge leaf the low frame-number bits come from the address.
                let span = 1u64 << (9 * level);
                let offset_pages = (va >> 12) & (span - 1);
                return Some(Translation {
                    pfn: F::pfn_of(pte) + offset_pages,
                    perms: F::perms_of(pte),
                    accessed: F::is_accessed(pte),
                });
            }
            if level == 0 {
                return None;
            }
            table = F::pfn_of(pte);
        }
        None
    }

    /// Translate `va` with nothing but reads of `mem` (T82): no `Mm`, so no frame lock; each entry is read once, and a walk that meets a
    /// table being edited sees either the entry before the edit or the one after it (an aligned 64-bit read). For the kernel's trap path,
    /// which must tell a stale entry this hart cached from a real fault before it may take a memory lock. Whether the tables it follows
    /// can be freed under it is the caller's business (the kernel's are never freed: `arch::trap::stale_entry`). Agrees with
    /// [`translate`](Self::translate) on a table nobody edits (`kcore/tests/pagetable_walk.rs`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `translate`: indices below 512, the span 1 << (9 * level) with level < 4
    pub fn translate_unlocked<M: PhysMem>(&self, mem: &M, va: u64) -> Option<Translation> {
        if !F::is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        let mut level = F::LEVELS;
        while level > 0 {
            level -= 1;
            let pte = mem.read_u64((table << 12) | (index(va, level) << 3));
            if !F::is_valid(pte) {
                return None;
            }
            if F::is_leaf(pte, level) {
                let span = 1u64 << (9 * level);
                return Some(Translation {
                    pfn: F::pfn_of(pte) + ((va >> 12) & (span - 1)),
                    perms: F::perms_of(pte),
                    accessed: F::is_accessed(pte),
                });
            }
            table = F::pfn_of(pte);
        }
        // (a pointer entry at level 0: not a mapping)
        None
    }

    /// Call `f(va, translation, level)` for every leaf mapping, in address order.
    /// `level` is 0 for a 4 KiB page, 1 for 2 MiB, 2 for 1 GiB. Used to audit a
    /// table (for example: no leaf is both writable and executable).
    pub fn for_each_leaf<M: PhysMem>(&self, mm: &Mm<M>, f: &mut dyn FnMut(u64, Translation, u32)) {
        #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0
        fn walk<F: PageTableFormat, M: PhysMem>(
            mm: &Mm<M>,
            table: Pfn,
            level: u32,
            prefix: u64,
            f: &mut dyn FnMut(u64, Translation, u32),
        ) {
            for i in 0..512u64 {
                let pte = mm.mem.read_u64((table << 12) + i * 8);
                if !F::is_valid(pte) {
                    continue;
                }
                let va = prefix | (i << (12 + 9 * level));
                if F::is_leaf(pte, level) {
                    f(
                        F::extend(va),
                        Translation {
                            pfn: F::pfn_of(pte),
                            perms: F::perms_of(pte),
                            accessed: F::is_accessed(pte),
                        },
                        level,
                    );
                } else if level > 0 {
                    walk::<F, M>(mm, F::pfn_of(pte), level - 1, va, f);
                }
            }
        }
        walk::<F, M>(mm, self.root, F::LEVELS.saturating_sub(1), 0, f);
    }

    /// The frames a walk finds under `[start, end)` (T227's walk oracle: an independent count of what a window of the kernel's table holds,
    /// against the formulas that derive it from a counter): every table frame below the root whose span meets the range, and every leaf
    /// in it (a huge leaf counts the frames of its whole span). The root is not counted. `start` and `end` are canonical addresses of one
    /// half (`end` may be 0 for the top of the upper half); the walk reads only the entries whose span meets the range.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; spans are 1 << (12 + 9 * level) with level < 4; the span's end is computed with wrapping arithmetic and compared as a range end where 0 is the top of the address space
    pub fn frames_in_range<M: PhysMem>(&self, mm: &Mm<M>, start: u64, end: u64) -> RangeFrames {
        fn walk<F: PageTableFormat, M: PhysMem>(
            mm: &Mm<M>,
            table: Pfn,
            level: u32,
            prefix: u64,
            (start, end): (u64, u64),
            out: &mut RangeFrames,
        ) {
            let shift = 12 + 9 * level;
            for i in 0..512u64 {
                let lo = F::extend(prefix | (i << shift));
                let hi = lo.wrapping_add(1u64 << shift); // (0: the span ends at the top of the address space)
                let below = end != 0 && lo >= end;
                let above = hi != 0 && hi <= start;
                if below || above {
                    continue;
                }
                let pte = mm.mem.read_u64((table << 12) + i * 8);
                if !F::is_valid(pte) {
                    continue;
                }
                if F::is_leaf(pte, level) {
                    out.pages += 1u64 << (9 * level);
                } else if level > 0 {
                    out.tables += 1;
                    walk::<F, M>(
                        mm,
                        F::pfn_of(pte),
                        level - 1,
                        prefix | (i << shift),
                        (start, end),
                        out,
                    );
                }
            }
        }
        let mut out = RangeFrames::default();
        walk::<F, M>(
            mm,
            self.root,
            F::LEVELS.saturating_sub(1),
            0,
            (start, end),
            &mut out,
        );
        out
    }

    /// Call `f` with every frame a leaf of the lower (user) half names: one for a page, every frame of its span for a block. Reads the tables
    /// as [`PageTable::table_frames`] does. The frame ledger's walk of the mappings (J6 L1).
    pub fn for_each_user_frame<M: PhysMem>(&self, mem: &M, f: &mut dyn FnMut(Pfn)) {
        #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0; a leaf's span lies in the physical address space
        fn walk<F: PageTableFormat, M: PhysMem>(
            mem: &M,
            table: Pfn,
            level: u32,
            slots: u64,
            f: &mut dyn FnMut(Pfn),
        ) {
            for i in 0..slots {
                let pte = mem.read_u64((table << 12) + i * 8);
                if !F::is_valid(pte) {
                    continue;
                }
                if F::is_leaf(pte, level) {
                    let first = F::pfn_of(pte);
                    for k in 0..1u64 << (9 * level) {
                        f(first + k);
                    }
                } else if level > 0 {
                    walk::<F, M>(mem, F::pfn_of(pte), level - 1, 512, f);
                }
            }
        }
        walk::<F, M>(mem, self.root, F::LEVELS.saturating_sub(1), 256, f);
    }

    /// The frames this table occupies: the root and every table below an entry that is valid and not a leaf, found by reading the
    /// tables as the hardware would (the caller says how it reads memory: a table being edited by another hart reads as one or the other state, never a fault). With `user_half_only` only the lower half of the root is followed (a process's table: the upper half is
    /// the kernel's, shared, and counted once with the kernel's own table). The frame-ledger audit's measure (T294).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0; the count is bounded by the frames there are
    pub fn table_frames<M: PhysMem>(&self, mem: &M, user_half_only: bool) -> u64 {
        fn walk<F: PageTableFormat, M: PhysMem>(
            mem: &M,
            table: Pfn,
            level: u32,
            slots: u64,
        ) -> u64 {
            let mut n = 1;
            if level > 0 {
                for i in 0..slots {
                    let pte = mem.read_u64((table << 12) + i * 8);
                    if F::is_valid(pte) && !F::is_leaf(pte, level) {
                        n += walk::<F, M>(mem, F::pfn_of(pte), level - 1, 512);
                    }
                }
            }
            n
        }
        walk::<F, M>(
            mem,
            self.root,
            F::LEVELS.saturating_sub(1),
            if user_half_only { 256 } else { 512 },
        )
    }

    /// Free every table frame (the root too). The leaves must be unmapped (or are
    /// not ours to free): their frames are not touched.
    pub fn destroy<M: PhysMem>(self, mm: &mut Mm<M>) {
        #[allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below 512; level decreases only while it is above 0
        fn walk<F: PageTableFormat, M: PhysMem>(mm: &mut Mm<M>, table: Pfn, level: u32) {
            if level > 0 {
                for i in 0..512 {
                    let pte = mm.mem.read_u64((table << 12) + i * 8);
                    if F::is_valid(pte) && !F::is_leaf(pte, level) {
                        walk::<F, M>(mm, F::pfn_of(pte), level - 1);
                    }
                }
            }
            let _ = mm.db.dec(table);
        }
        walk::<F, M>(mm, self.root, F::LEVELS.saturating_sub(1));
    }
}

/// Cut the frames `first .. first + count` into the largest aligned pages up to `max_level` (a page of level `l` is `1 << (9 * l)` frames,
/// aligned to that many frames): `(frame, level)` in address order, small pages at unaligned edges. Every frame is covered exactly once.
/// `max_level` is clamped to 3 (a 512 GiB page is the most any format here has); a range reaching the top of the frame-number space is
/// cut short at it.
pub fn plan_range(first: Pfn, count: u64, max_level: u32) -> PlanRange {
    PlanRange {
        next: first,
        end: first.saturating_add(count),
        max_level: max_level.min(3),
    }
}

/// The iterator of [`plan_range`].
pub struct PlanRange {
    next: Pfn,
    end: Pfn,
    max_level: u32,
}

impl Iterator for PlanRange {
    type Item = (Pfn, u32);

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the span is 1 << (9 * level) with level at most max_level (below 7), and next + span is at most end
    fn next(&mut self) -> Option<(Pfn, u32)> {
        if self.next >= self.end {
            return None;
        }
        let mut level = self.max_level;
        loop {
            let span = 1u64 << (9 * level);
            if level == 0 || (self.next.is_multiple_of(span) && self.end - self.next >= span) {
                let out = (self.next, level);
                self.next += span;
                return Some(out);
            }
            level -= 1;
        }
    }
}
