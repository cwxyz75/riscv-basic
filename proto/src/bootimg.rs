//! The boot image (S4-SPEC section 3): a flat archive of the user programs and fixture
//! files that the kernel turns into one VMO for `init`.
//!
//! Layout: `"BIMG"`, `count:u32`, then `count` entries of `name_len:u16, name, offset:u32,
//! size:u32`, then the data; every entry's data starts at a page (4096-byte) boundary, and every byte of the data area that is no
//! file's is zero (T307, T29): a page-granular VMO child of one file's pages (`memfsd`'s `GETVMO`) shows that file and zeros, nothing
//! of another file.

use crate::{rd_u16, rd_u32};
use alloc::vec::Vec;

pub const MAGIC: [u8; 4] = *b"BIMG";
pub const MAX_ENTRIES: usize = 256;
pub const MAX_NAME: usize = 255;
/// Every entry's data starts at a multiple of this (a page).
pub const ALIGN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub offset: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootImageError {
    BadMagic,
    Truncated,
    TooMany,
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
}

/// Does any name equal `a` followed by `/` and more of another name?
fn has_conflict(names: &[&[u8]]) -> bool {
    names.iter().any(|a| {
        names
            .iter()
            .any(|b| b.len() > a.len() && b.starts_with(a) && b[a.len()] == b'/')
    })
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
pub fn build(files: &[(&[u8], &[u8])]) -> Result<Vec<u8>, BootImageError> {
    if files.len() > MAX_ENTRIES {
        return Err(BootImageError::TooMany);
    }
    let all: Vec<&[u8]> = files.iter().map(|(n, _)| *n).collect();
    for (i, n) in all.iter().enumerate() {
        if all[..i].contains(n) {
            return Err(BootImageError::DuplicateName);
        }
    }
    if has_conflict(&all) {
        return Err(BootImageError::Conflict);
    }
    let mut table = 8usize;
    for (name, _) in files {
        if !valid_name(name) {
            return Err(BootImageError::BadName);
        }
        table += 2 + name.len() + 8;
    }
    let mut offset = align_page(table);
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    let mut offsets = Vec::new();
    for (name, data) in files {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        let off = u32::try_from(offset).map_err(|_| BootImageError::TooBig)?;
        let size = u32::try_from(data.len()).map_err(|_| BootImageError::TooBig)?;
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        offsets.push(offset);
        offset = align_page(offset + data.len());
    }
    for ((_, data), off) in files.iter().zip(offsets) {
        out.resize(off, 0);
        out.extend_from_slice(data);
    }
    out.resize(offset, 0);
    Ok(out)
}

/// `n` rounded up to a page.
pub fn align_page(n: usize) -> usize {
    n.div_ceil(ALIGN) * ALIGN
}

/// Parse and validate a whole image: the table, and that every byte after the table that is no file's is zero.
pub fn parse(img: &[u8]) -> Result<Vec<Entry>, BootImageError> {
    let entries = parse_prefix(img, img.len())?;
    let table_end = table_len(img, entries.len());
    let mut spans: Vec<(usize, usize)> = entries
        .iter()
        .map(|e| (e.offset as usize, e.offset as usize + e.size as usize))
        .collect();
    spans.sort();
    let mut at = table_end;
    for (start, end) in spans.into_iter().chain([(img.len(), img.len())]) {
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
pub fn parse_prefix(img: &[u8], total_len: usize) -> Result<Vec<Entry>, BootImageError> {
    if img.get(0..4).ok_or(BootImageError::Truncated)? != MAGIC {
        return Err(BootImageError::BadMagic);
    }
    let count = rd_u32(img, 4).ok_or(BootImageError::Truncated)? as usize;
    if count > MAX_ENTRIES {
        return Err(BootImageError::TooMany);
    }
    let mut at = 8usize;
    let mut entries: Vec<Entry> = Vec::new();
    for _ in 0..count {
        let n = rd_u16(img, at).ok_or(BootImageError::Truncated)? as usize;
        if n == 0 || n > MAX_NAME {
            return Err(BootImageError::BadName);
        }
        let name = img
            .get(at + 2..at + 2 + n)
            .ok_or(BootImageError::Truncated)?
            .to_vec();
        if !valid_name(&name) {
            return Err(BootImageError::BadName);
        }
        let offset = rd_u32(img, at + 2 + n).ok_or(BootImageError::Truncated)?;
        let size = rd_u32(img, at + 6 + n).ok_or(BootImageError::Truncated)?;
        at += 10 + n;
        if entries.iter().any(|e| e.name == name) {
            return Err(BootImageError::DuplicateName);
        }
        entries.push(Entry { name, offset, size });
    }
    let all: Vec<&[u8]> = entries.iter().map(|e| e.name.as_slice()).collect();
    if has_conflict(&all) {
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
    let mut spans: Vec<(u32, u32)> = entries
        .iter()
        .filter(|e| e.size > 0)
        .map(|e| (e.offset, e.offset + e.size))
        .collect();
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
