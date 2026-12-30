//! The vector of `socket_readv` and `socket_writev` (IPK3): the record's checks, the vector's, and a cursor that maps a position in the joined bytes to the
//! caller's buffers. Pure: the copies are the caller's (the kernel's with the address-space lock, the host tests' with a byte array), so the one-segment
//! `socket_read` and `socket_write` and the vectored calls go through the same code.

use abi::socket_vec::{ARGS_BYTES, ARGS_V1, IOV_BYTES, IOV_MAX};
use abi::status::Status;
use alloc::vec::Vec;

/// One buffer of the vector: where it is in the caller's memory and how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Iov {
    pub ptr: u64,
    pub len: u64,
}

/// The record `socket_readv` and `socket_writev` take, once checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VecArgs {
    /// Where the vector is: `count` entries of `IOV_BYTES` each.
    pub iov: u64,
    pub count: usize,
    pub flags: u64,
}

/// The record's checks: `size` is [`ARGS_BYTES`] and the version is [`ARGS_V1`] (INVALID_ARGS), the count is at most [`IOV_MAX`] (INVALID_ARGS: the call is
/// refused before anything moves). `rec` is the `ARGS_BYTES` the caller's record held.
pub fn parse_args(rec: &[u8], size: u64) -> Result<VecArgs, Status> {
    if size != ARGS_BYTES as u64 || rec.len() < ARGS_BYTES {
        return Err(Status::InvalidArgs);
    }
    let word = |i: usize| {
        let mut b = [0u8; 8];
        for (d, s) in b.iter_mut().zip(rec.iter().skip(i.saturating_mul(8))) {
            *d = *s;
        }
        u64::from_le_bytes(b)
    };
    if word(0) != ARGS_V1 || word(2) > IOV_MAX {
        return Err(Status::InvalidArgs);
    }
    Ok(VecArgs {
        iov: word(1),
        count: usize::try_from(word(2)).unwrap_or(usize::MAX),
        flags: word(3),
    })
}

/// One entry of the vector from its `IOV_BYTES`: INVALID_ARGS for a buffer that runs past the address space.
pub fn parse_entry(e: &[u8; IOV_BYTES]) -> Result<Iov, Status> {
    let (p, l) = e.split_at(8);
    let ptr = u64::from_le_bytes(p.try_into().unwrap_or([0; 8]));
    let len = u64::from_le_bytes(l.try_into().unwrap_or([0; 8]));
    if ptr.checked_add(len).is_none() {
        return Err(Status::InvalidArgs);
    }
    Ok(Iov { ptr, len })
}

/// The vector's entries from the bytes the caller's memory held (`IOV_BYTES` each), and the total of their lengths. A buffer that runs past the address space
/// is INVALID_ARGS; a total over `max_total` is TOO_BIG (the one `socket_write` and `socket_read` give for a length over `SOCKET_IO_MAX`). `out` has the
/// room (made before any lock by the caller: `count` entries).
pub fn parse_iov(raw: &[u8], max_total: usize, out: &mut Vec<Iov>) -> Result<usize, Status> {
    let mut total = 0usize;
    let mut too_big = false;
    for e in raw.as_chunks::<IOV_BYTES>().0 {
        let e = parse_entry(e)?;
        total = total.saturating_add(usize::try_from(e.len).unwrap_or(usize::MAX));
        too_big |= total > max_total;
        out.push(e);
    }
    if too_big {
        return Err(Status::TooBig);
    }
    Ok(total)
}

/// A position in the joined bytes of a vector, remembered between calls so that pieces asked for in order cost nothing to find; a position before the
/// remembered one starts again from the first buffer (at most [`IOV_MAX`] steps).
#[derive(Debug, Clone, Copy)]
pub struct Cursor<'a> {
    iov: &'a [Iov],
    /// The buffer the cursor is at, and the position in the joined bytes of its first byte.
    at: usize,
    start: u64,
}

impl<'a> Cursor<'a> {
    pub fn new(iov: &'a [Iov]) -> Cursor<'a> {
        Cursor {
            iov,
            at: 0,
            start: 0,
        }
    }

    /// The bytes from joined position `pos`, at most `want` of them, that are contiguous in the caller's memory: their address and count. Empty buffers are
    /// passed over. `None` at the end of the vector.
    pub fn piece(&mut self, pos: u64, want: usize) -> Option<(u64, usize)> {
        if pos < self.start {
            self.at = 0;
            self.start = 0;
        }
        loop {
            let e = self.iov.get(self.at)?;
            let end = self.start.saturating_add(e.len);
            if pos >= end {
                self.at = self.at.saturating_add(1);
                self.start = end;
                continue;
            }
            let within = pos.saturating_sub(self.start);
            let n = e.len.saturating_sub(within).min(want as u64);
            return Some((
                e.ptr.saturating_add(within),
                usize::try_from(n).unwrap_or(want),
            ));
        }
    }

    /// Hand `bytes`, which are the joined bytes from position `pos`, to `f` in the pieces the buffers cut them into: the address and the part. Stops at the
    /// first error of `f`, and with `Err(missing)` when the vector ends before `bytes` do.
    pub fn scatter<E>(
        &mut self,
        pos: u64,
        bytes: &[u8],
        mut f: impl FnMut(u64, &[u8]) -> Result<(), E>,
        short: E,
    ) -> Result<(), E> {
        let mut done = 0usize;
        while done < bytes.len() {
            let left = bytes.len().saturating_sub(done);
            let Some((addr, n)) = self.piece(pos.saturating_add(done as u64), left) else {
                return Err(short);
            };
            let Some(part) = bytes.get(done..done.saturating_add(n)) else {
                return Err(short);
            };
            f(addr, part)?;
            done = done.saturating_add(n);
        }
        Ok(())
    }

    /// Append the joined bytes `[pos, pos + n)` to `out` by `copy` (the address and the count of each piece, appending to `out`): false when the vector ends
    /// first or `copy` fails.
    pub fn gather(
        &mut self,
        pos: u64,
        n: usize,
        out: &mut Vec<u8>,
        mut copy: impl FnMut(u64, usize, &mut Vec<u8>) -> bool,
    ) -> bool {
        let mut done = 0usize;
        while done < n {
            let Some((addr, k)) =
                self.piece(pos.saturating_add(done as u64), n.saturating_sub(done))
            else {
                return false;
            };
            if !copy(addr, k, out) {
                return false;
            }
            done = done.saturating_add(k);
        }
        true
    }
}
