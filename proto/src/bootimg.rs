//! The boot image (S4-SPEC section 3): a flat archive of the user programs and fixture
//! files that the kernel turns into one VMO for `init`.
//!
//! Layout: `"BIMG"`, `count:u32`, then `count` entries of `name_len:u16, name, offset:u32,
//! size:u32`, then the data; every entry's data starts at a page (4096-byte) boundary, and every byte of the data area that is no
//! file's is zero (T307, T29): a page-granular VMO child of one file's pages (`memfsd`'s `GETVMO`) shows that file and zeros, nothing
//! of another file.
//!
//! The image has no count of entries of its own (KLIM4, OD407 (4)): the table's bytes bound it (an entry takes at least 11 bytes of table), and the offsets and
//! sizes are 32 bits, a wire format: **a boot image is at most 4 GiB**.

use crate::{rd_u16, rd_u32};
use falloc::{FVec, NoMemory};

pub const MAGIC: [u8; 4] = *b"BIMG";
/// The least bytes an entry takes in the table: `name_len:u16`, a name of one byte, `offset:u32`, `size:u32`. A `count` that the bytes cannot hold is
/// [`BootImageError::Truncated`] before anything is allocated for it.
pub const MIN_ENTRY_BYTES: usize = 11;
pub const MAX_NAME: usize = 255;
/// Every entry's data starts at a multiple of this (a page).
pub const ALIGN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    /// The entry's name, a slice of the image the table was read from.
    pub name: &'a [u8],
    pub offset: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootImageError {
    BadMagic,
    Truncated,
    BadName,
    DuplicateName,
    /// Data outside the image or before the table's end.
    BadExtent,
    /// An entry's data does not start at a page boundary (`ALIGN`).
    BadOffset,
    /// A byte of the data area that is no file's is not zero (the whole image is checked: [`parse`] only).
    BadPadding,
    /// Building: a size does not fit 32 bits.
    TooBig,
    /// Two entries share bytes.
    Overlap,
    /// A name is also a directory another name lives in (`bin` and `bin/ls`).
    Conflict,
    /// The heap refused the room the work needs (the sorted names, the entries, the image): nothing was kept.
    NoMemory,
}

impl From<NoMemory> for BootImageError {
    fn from(_: NoMemory) -> BootImageError {
        BootImageError::NoMemory
    }
}

/// The names, sorted (a vector of the slices: the names themselves are borrowed).
fn sorted<'a>(names: &[&'a [u8]]) -> Result<FVec<&'a [u8]>, NoMemory> {
    let mut v = FVec::try_from_slice(names)?;
    v.sort_unstable();
    Ok(v)
}

/// Does any name equal `a` followed by `/` and more of another name? Each name's directory prefixes (the bytes before each `/`) are looked up among the
/// sorted names: no pass over every pair (at most `MAX_NAME` lookups of a binary search a name).
fn has_conflict(names: &[&[u8]]) -> Result<bool, NoMemory> {
    let sorted = sorted(names)?;
    Ok(names.iter().any(|b| {
        b.iter()
            .enumerate()
            .filter(|&(_, &c)| c == b'/')
            .any(|(at, _)| {
                b.get(..at)
                    .is_some_and(|dir| sorted.binary_search(&dir).is_ok())
            })
    }))
}

/// Is a name there twice? Sorted, then neighbours compared: no pass over every pair.
fn has_duplicate(names: &[&[u8]]) -> Result<bool, NoMemory> {
    let sorted = sorted(names)?;
    Ok(sorted.windows(2).any(|w| w[0] == w[1]))
}

/// An image name is a relative path of non-empty components, none of them `.` or `..`, with
/// no NUL (memfsd builds `/bin` and `/home` from these names).
fn valid_name(n: &[u8]) -> bool {
    !n.is_empty()
        && n.len() <= MAX_NAME
        && !n.contains(&0)
        && n.split(|&b| b == b'/')
            .all(|c| !c.is_empty() && c != b"." && c != b"..")
}

/// Build an image from `(name, data)` pairs, in order.
pub fn build(files: &[(&[u8], &[u8])]) -> Result<FVec<u8>, BootImageError> {
    let all: FVec<&[u8]> = FVec::try_collect(files.iter().map(|(n, _)| *n))?;
    if has_duplicate(&all)? {
        return Err(BootImageError::DuplicateName);
    }
    if has_conflict(&all)? {
        return Err(BootImageError::Conflict);
    }
    let mut table = 8usize;
    for (name, _) in files {
        if !valid_name(name) {
            return Err(BootImageError::BadName);
        }
        table += 2 + name.len() + 8;
    }
    // (each entry's offset is where the one before ends, rounded up to a page: the whole size is known before anything is written, so the room is made once)
    let mut total = align_page(table);
    for (_, data) in files {
        total = align_page(total + data.len());
    }
    let mut out = FVec::try_with_capacity(total)?;
    let mut offset = align_page(table);
    out.try_extend_from_slice(&MAGIC)?;
    out.try_extend_from_slice(&(files.len() as u32).to_le_bytes())?;
    for (name, data) in files {
        out.try_extend_from_slice(&(name.len() as u16).to_le_bytes())?;
        out.try_extend_from_slice(name)?;
        let off = u32::try_from(offset).map_err(|_| BootImageError::TooBig)?;
        let size = u32::try_from(data.len()).map_err(|_| BootImageError::TooBig)?;
        out.try_extend_from_slice(&off.to_le_bytes())?;
        out.try_extend_from_slice(&size.to_le_bytes())?;
        offset = align_page(offset + data.len());
    }
    let mut at = align_page(table);
    for (_, data) in files {
        out.try_resize(at, 0)?;
        out.try_extend_from_slice(data)?;
        at = align_page(at + data.len());
    }
    out.try_resize(offset, 0)?;
    Ok(out)
}

/// `n` rounded up to a page.
pub fn align_page(n: usize) -> usize {
    n.div_ceil(ALIGN) * ALIGN
}

/// Parse and validate a whole image: the table, and that every byte after the table that is no file's is zero.
pub fn parse(img: &[u8]) -> Result<FVec<Entry<'_>>, BootImageError> {
    let entries = parse_prefix(img, img.len())?;
    let table_end = table_len(img, entries.len());
    let mut spans: FVec<(usize, usize)> = FVec::try_collect(
        entries
            .iter()
            .map(|e| (e.offset as usize, e.offset as usize + e.size as usize)),
    )?;
    spans.sort();
    let mut at = table_end;
    for (start, end) in spans.iter().copied().chain([(img.len(), img.len())]) {
        if img
            .get(at..start)
            .is_some_and(|gap| gap.iter().any(|&b| b != 0))
        {
            return Err(BootImageError::BadPadding);
        }
        at = at.max(end);
    }
    Ok(entries)
}

/// The length of the table of a parsed image with `count` entries.
fn table_len(img: &[u8], count: usize) -> usize {
    let mut at = 8usize;
    for _ in 0..count {
        at += 10 + rd_u16(img, at).map_or(0, usize::from);
    }
    at
}

/// Like [`parse`] when only a *prefix* of the image is in memory (at least the whole table) and
/// the image is `total_len` bytes long: the extents are checked against `total_len`.
pub fn parse_prefix(img: &[u8], total_len: usize) -> Result<FVec<Entry<'_>>, BootImageError> {
    if img.get(0..4).ok_or(BootImageError::Truncated)? != MAGIC {
        return Err(BootImageError::BadMagic);
    }
    let count = rd_u32(img, 4).ok_or(BootImageError::Truncated)? as usize;
    // (a count the table's bytes cannot hold is refused before anything is allocated for it: the bytes bound the entries)
    if count
        .checked_mul(MIN_ENTRY_BYTES)
        .and_then(|n| n.checked_add(8))
        .is_none_or(|n| n > img.len())
    {
        return Err(BootImageError::Truncated);
    }
    let mut at = 8usize;
    let mut entries: FVec<Entry<'_>> = FVec::try_with_capacity(count)?;
    for _ in 0..count {
        let n = rd_u16(img, at).ok_or(BootImageError::Truncated)? as usize;
        if n == 0 || n > MAX_NAME {
            return Err(BootImageError::BadName);
        }
        let name = img
            .get(at + 2..at + 2 + n)
            .ok_or(BootImageError::Truncated)?;
        if !valid_name(name) {
            return Err(BootImageError::BadName);
        }
        let offset = rd_u32(img, at + 2 + n).ok_or(BootImageError::Truncated)?;
        let size = rd_u32(img, at + 6 + n).ok_or(BootImageError::Truncated)?;
        at += 10 + n;
        entries.try_push(Entry { name, offset, size })?;
    }
    let all: FVec<&[u8]> = FVec::try_collect(entries.iter().map(|e| e.name))?;
    if has_duplicate(&all)? {
        return Err(BootImageError::DuplicateName);
    }
    if has_conflict(&all)? {
        return Err(BootImageError::Conflict);
    }
    for e in &entries {
        let end = (e.offset as usize)
            .checked_add(e.size as usize)
            .ok_or(BootImageError::BadExtent)?;
        if !(e.offset as usize).is_multiple_of(ALIGN) {
            return Err(BootImageError::BadOffset);
        }
        if (e.offset as usize) < at || end > total_len {
            return Err(BootImageError::BadExtent);
        }
    }
    // No two non-empty extents may share bytes.
    let mut spans: FVec<(u32, u32)> = FVec::try_collect(
        entries
            .iter()
            .filter(|e| e.size > 0)
            .map(|e| (e.offset, e.offset + e.size)),
    )?;
    spans.sort();
    if spans.windows(2).any(|w| w[0].1 > w[1].0) {
        return Err(BootImageError::Overlap);
    }
    Ok(entries)
}

/// The bytes of the entry called `name`.
pub fn find<'a>(img: &'a [u8], entries: &[Entry], name: &[u8]) -> Option<&'a [u8]> {
    let e = entries.iter().find(|e| e.name == name)?;
    img.get(e.offset as usize..(e.offset as usize).checked_add(e.size as usize)?)
}
