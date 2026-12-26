//! Wire formats of the S4 userland (S4-SPEC.md sections 5-8): pure functions over byte
//! slices, `no_std`, `forbid(unsafe_code)`. Every decoder validates before it
//! allocates and returns an error for any malformed input; none may panic (the tests
//! include a mutation fuzz). Everything is little endian.
//!
//! **Encoders write into a reserved buffer** (FA4, OD422): `encode_x_into(&mut FVec<u8>, ..) -> Result<(), NoMemory>` reserves the message's exact size
//! once and then writes, so a refused allocation answers `NoMemory` and leaves the buffer as it was; `encode_x(..) -> Result<FVec<u8>, NoMemory>` is the
//! same into a new buffer. A decoder borrows the message and returns slices and iterators over it. Only `net`, `netledger` and `tty` still link `alloc` (FA10
//! and FA8 convert them): every other module is plain `core` plus `falloc`.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod blk;
pub mod bootimg;
pub mod clock;
pub mod console;
pub mod devmgr;
pub mod file;
pub mod frame;
pub mod launch;
pub mod memd;
pub mod net;
pub mod netledger;
pub mod procfs;
pub mod random;
pub mod spawn;
pub mod startup;
pub mod tty;
pub mod unixrec;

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

/// The writer an `encode_x_into` makes: room for the whole message is reserved once, and then each put appends to it. A put that finds no room (the
/// size given to [`Enc::new`] was too small: a bug the tests catch) is remembered, and [`Enc::done`] then cuts the buffer back to where it began and says
/// `NoMemory`, so a message is whole or absent, never half written.
pub(crate) struct Enc<'a> {
    out: &'a mut falloc::FVec<u8>,
    start: usize,
    failed: bool,
}

impl<'a> Enc<'a> {
    /// Reserve exactly `n` more bytes in `out`, or `NoMemory` (and `out` is as it was).
    pub(crate) fn new(
        out: &'a mut falloc::FVec<u8>,
        n: usize,
    ) -> Result<Enc<'a>, falloc::NoMemory> {
        out.try_reserve_exact(n)?;
        Ok(Enc {
            start: out.len(),
            out,
            failed: false,
        })
    }

    pub(crate) fn bytes(&mut self, b: &[u8]) -> &mut Self {
        // (the size given to `new` is exact: a put that finds no room is a wrong size, never a second allocation)
        let room = self.out.capacity().saturating_sub(self.out.len());
        debug_assert!(room >= b.len(), "an encoder was given too small a size");
        if room < b.len() || self.out.try_extend_from_slice(b).is_err() {
            self.failed = true;
        }
        self
    }

    pub(crate) fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    pub(crate) fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    pub(crate) fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    pub(crate) fn i32(&mut self, v: i32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    pub(crate) fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    /// End: `Ok`, or the buffer cut back to its start and `NoMemory`.
    pub(crate) fn done(self) -> Result<(), falloc::NoMemory> {
        if self.failed {
            self.out.truncate(self.start);
            Err(falloc::NoMemory)
        } else {
            Ok(())
        }
    }
}

/// `encode_x(..)` from `encode_x_into`: a new buffer, or `NoMemory`.
pub(crate) fn new_buf(
    f: impl FnOnce(&mut falloc::FVec<u8>) -> Result<(), falloc::NoMemory>,
) -> Result<falloc::FVec<u8>, falloc::NoMemory> {
    let mut v = falloc::FVec::new();
    f(&mut v)?;
    Ok(v)
}
