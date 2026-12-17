//! Wire formats of the S4 userland (S4-SPEC.md sections 5-8): pure functions over byte
//! slices, `no_std` + `alloc`, `forbid(unsafe_code)`. Every decoder validates before it
//! allocates and returns an error for any malformed input; none may panic (the tests
//! include a mutation fuzz). Everything is little endian.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod blk;
pub mod bootimg;
pub mod clock;
pub mod console;
pub mod devmgr;
pub mod file;
pub mod launch;
pub mod memd;
pub mod net;
pub mod netledger;
pub mod procfs;
pub mod random;
pub mod retry;
pub mod spawn;
pub mod startup;
pub mod tty;

pub(crate) fn rd_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
pub(crate) fn rd_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
pub(crate) fn rd_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// A reservation for a buffer a server builds: `true` if `n` bytes could be reserved in `v`. The runtime's is [`reserve_exact`]; a host test
/// passes one that refuses (QDEF0: a server that cannot grow refuses with NO_MEMORY and keeps running).
pub type Reserve<'a> = &'a mut dyn FnMut(&mut alloc::vec::Vec<u8>, usize) -> bool;

/// The real reservation: `try_reserve_exact`, so a refused allocation is `false` and not an abort.
pub fn reserve_exact(v: &mut alloc::vec::Vec<u8>, n: usize) -> bool {
    v.try_reserve_exact(n).is_ok()
}

/// The concatenation of `parts`, or `None` if the reservation is refused.
pub fn build(parts: &[&[u8]], reserve: Reserve<'_>) -> Option<alloc::vec::Vec<u8>> {
    let mut v = alloc::vec::Vec::new();
    if !reserve(&mut v, parts.iter().map(|p| p.len()).sum()) {
        return None;
    }
    for p in parts {
        v.extend_from_slice(p);
    }
    Some(v)
}
