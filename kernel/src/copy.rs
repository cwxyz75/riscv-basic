//! The copy between kernel memory and a frame reached through the direct map (`kmem`'s `PhysMem::read_bytes` and `write_bytes`): every byte
//! of a `read`, a `write`, a message and a program's image passes through it. The trait's own build each word of a slice that is not known
//! to be aligned from its eight bytes, some 45 instructions a word; this is under ten. Host-tested in `kcore/tests/direct_copy.rs`, which
//! takes this file in by path (the kernel is no host crate).

use core::ptr::{read_volatile, write_volatile};

/// Copy `len` bytes from `src` to `dst`, going forwards, for every alignment of either.
///
/// * **Only the two ranges are touched**: no access reads a byte outside `[src, src + len)` or writes one outside `[dst, dst + len)`,
///   not even within an aligned word that lies partly in a range. A word is read or written only where it lies inside whole.
/// * **Volatile**, as the word accesses of `PhysMem` are: each access is made as written, so the compiler turns none into a call of
///   `memcpy` (which may read around its source) and none into vector code. Each is aligned, so none can trap for that.
/// * **No word goes whole for sure**: a word of either side may be copied byte by byte. What must not tear is read and written with
///   `PhysMem::read_u64` and `write_u64`.
/// * **Overlap** is not allowed. Ranges that do overlap get unspecified bytes in `[dst, dst + len)`; no access leaves the ranges.
///
/// # Safety
/// `src` is valid for reads of `len` bytes and `dst` for writes of `len` bytes, and the two do not overlap.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `i <= len` throughout: each step adds at most what the test before it found left
pub unsafe fn copy_bytes(src: *const u8, dst: *mut u8, len: usize) {
    // bytes to a word of the destination
    let head = dst.align_offset(8).min(len);
    // SAFETY: `head <= len`, so these are the first bytes of the caller's ranges.
    unsafe { bytes(src, dst, head) };
    let mut i = head;
    // whole words
    if len - i >= 8 {
        // SAFETY: what is left of the caller's ranges, whose destination is now at a word.
        i += unsafe { words(src.add(i), dst.add(i), len - i) };
    }
    // what is left: under two words
    // SAFETY: the last `len - i` bytes of the caller's ranges.
    unsafe { bytes(src.add(i), dst.add(i), len - i) };
}

/// `n` bytes, one by one.
///
/// # Safety
/// As [`copy_bytes`] for `n` bytes.
#[inline(always)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `i < n`
unsafe fn bytes(src: *const u8, dst: *mut u8, n: usize) {
    let mut i = 0usize;
    while i < n {
        // SAFETY: `i < n`, inside both ranges.
        unsafe { write_volatile(dst.add(i), read_volatile(src.add(i))) };
        i += 1;
    }
}

/// Words to `dst`, which is at a word, from the first `len` bytes of `src`: how many bytes were copied, at most `len`, less than
/// fifteen short of it.
///
/// # Safety
/// As [`copy_bytes`] for `len` bytes; `dst` is a multiple of 8.
#[inline(always)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `i <= len`, `ahead` and `past` are 1 to 7 where they are shifted by
unsafe fn words(src: *const u8, dst: *mut u8, len: usize) -> usize {
    let mut i = 0usize;
    // how far the source is past a word of its own
    let past = src as usize % 8;
    if past == 0 {
        while len - i >= 8 {
            // SAFETY: eight bytes from `i` are left in both ranges, and both addresses are multiples of 8.
            unsafe {
                let w = read_volatile(src.add(i).cast::<u64>());
                write_volatile(dst.add(i).cast::<u64>(), w);
            }
            i += 8;
        }
        return i;
    }
    // the `ahead` bytes up to the source's next word are taken one by one; each word after that gives its low `past` bytes to the
    // destination's word under way and keeps `ahead` for the next
    let ahead = 8 - past;
    if len < ahead + 8 {
        return 0;
    }
    let mut carry = 0u64;
    let mut j = 0usize;
    while j < ahead {
        // SAFETY: `j < ahead < len`.
        carry |= u64::from(unsafe { read_volatile(src.add(j)) }) << (8 * j);
        j += 1;
    }
    while len - i >= ahead + 8 {
        // SAFETY: the word at `i + ahead` is at a multiple of 8 of the source and ends at `i + ahead + 8 <= len`; the eight bytes of
        // the destination from `i` are left in its range and at a word.
        unsafe {
            let w = u64::from_le(read_volatile(src.add(i + ahead).cast::<u64>()));
            write_volatile(
                dst.add(i).cast::<u64>(),
                (carry | (w << (8 * ahead))).to_le(),
            );
            carry = w >> (8 * past);
        }
        i += 8;
    }
    i
}
