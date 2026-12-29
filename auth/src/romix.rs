//! scrypt (RFC 7914) over a working buffer the caller keeps: the mixing functions of sections 3 to 5 and the two PBKDF2-HMAC-SHA256 calls of section 6.
//!
//! `authd`'s own, in place of the `scrypt` crate, which allocates the working memory in every call and aborts the process when there is none. Here nothing is
//! allocated: the buffer of [`work_bytes`] bytes is reserved once, at startup, and is used by **one derivation at a time** (`authd` is a single thread and
//! `&mut` says so). The primitives are the crates' (PBKDF2, SHA-256, the Salsa20/8 core); the `scrypt` crate stays as the oracle of the differential test
//! (`tests/romix.rs`).

use pbkdf2::pbkdf2_hmac;
use salsa20::cipher::{typenum::U4, StreamCipherCore};
use salsa20::SalsaCore;
use sha2::Sha256;

/// The parameters are not ones scrypt is defined for, or the buffer is smaller than [`work_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bad;

/// The working memory a derivation needs: `B` (`p` blocks of `128 r` bytes), `V` (`N = 2^log_n` of them) and one more block of scratch. `None` for
/// parameters scrypt refuses (`N` must be below `2^(16 r)`; nothing zero) or a size that does not fit.
pub const fn work_bytes(log_n: u8, r: u32, p: u32) -> Option<usize> {
    // (at most 2^32 blocks: Integerify reads one 32-bit word)
    if log_n == 0 || log_n > 32 || r == 0 || p == 0 || log_n as u64 >= 16 * r as u64 {
        return None;
    }
    let blocks = (1u64 << log_n) + p as u64 + 1;
    match (128 * r as u64).checked_mul(blocks) {
        Some(n) if n <= usize::MAX as u64 => Some(n as usize),
        _ => None,
    }
}

/// `scrypt(password, salt, 2^log_n, r, p)` into `out`. What the buffer held during the derivation is zeroed before the return: the first block of `V`
/// is one cheap hash of the password, and the buffer outlives the request.
pub fn scrypt(
    password: &[u8],
    salt: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
    work: &mut [u8],
    out: &mut [u8],
) -> Result<(), Bad> {
    let need = work_bytes(log_n, r, p).ok_or(Bad)?;
    let work = work.get_mut(..need).ok_or(Bad)?;
    let block = 128 * r as usize;
    let (b, rest) = work.split_at_mut(block * p as usize);
    let (y, v) = rest.split_at_mut(block);
    pbkdf2_hmac::<Sha256>(password, salt, 1, b);
    for one in b.chunks_exact_mut(block) {
        ro_mix(one, v, y);
    }
    pbkdf2_hmac::<Sha256>(password, b, 1, out);
    work.fill(0);
    Ok(())
}

/// RFC 7914 section 5: `x` (one block) mixed through the table `v` (a power of two of blocks), with `y` as scratch of one block.
fn ro_mix(x: &mut [u8], v: &mut [u8], y: &mut [u8]) {
    let block = x.len();
    let n = v.len() / block;
    for vi in v.chunks_exact_mut(block) {
        vi.copy_from_slice(x);
        block_mix(vi, x);
    }
    for _ in 0..n {
        // Integerify: the first word of the last 64-byte block, modulo N (a power of two)
        let j = word(x, (block - 64) / 4) as usize & (n - 1);
        for ((y, x), v) in y.iter_mut().zip(x.iter()).zip(&v[j * block..]) {
            *y = x ^ v;
        }
        block_mix(y, x);
    }
}

/// RFC 7914 section 4: `b` is `2r` blocks of 64 bytes; the even-numbered results go to the first half of `out`, the odd ones to the second.
fn block_mix(b: &[u8], out: &mut [u8]) {
    let half = b.len() / 2;
    let mut x = [0u8; 64];
    x.copy_from_slice(&b[b.len() - 64..]);
    for (i, bi) in b.as_chunks::<64>().0.iter().enumerate() {
        for (x, bi) in x.iter_mut().zip(bi) {
            *x ^= bi;
        }
        salsa20_8(&mut x);
        let at = (i / 2) * 64 + (i % 2) * half;
        out[at..at + 64].copy_from_slice(&x);
    }
}

/// Word `i` of `b`, little-endian.
fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])
}

/// RFC 7914 section 3: the Salsa20/8 core (four double rounds and the feed-forward).
fn salsa20_8(x: &mut [u8; 64]) {
    let mut state = [0u32; 16];
    for (i, s) in state.iter_mut().enumerate() {
        *s = word(x, i);
    }
    SalsaCore::<U4>::from_raw_state(state).write_keystream_block(x.into());
}
