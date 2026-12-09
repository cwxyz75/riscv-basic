//! A generator for one hart (MLK4, OD315 (7), OD349): a [`Drbg`] that the hart alone touches, **keyed from the shared pool and rekeyed after a bounded
//! output**, so the shared pool's lock is taken once per [`REKEY_BYTES`] of output and not once per draw, as Linux's per-CPU CRNG draws its key from the
//! base generator and not the other way round.
//!
//! The pool is whatever the caller's `rekey` closure draws 32 bytes from (in the kernel the pool under its lock, the one take); the first draw of a hart keys it.
//! The generator is the same fast-key-erasure construction as the pool's (each request replaces the key that made it), so the stream a hart gives is forward
//! secret, and two harts' streams differ because each is keyed from a different output of the pool.
//!
//! **The bound.** [`REKEY_BYTES`] is 16 KiB of output: a request that would pass it rekeys first. The reason: what a compromise of one hart's state would
//! reveal is the next 16 KiB of that hart's stream and no more (the next rekey mixes in a fresh pool output, as a reseed does, `Drbg::reseed`, so it can only
//! add); the kernel's draws are 8 bytes a placement (`pool::below`), so a hart takes the pool's lock once per 2,048 placements; and a request is at most
//! `drbg::MAX_REQUEST`, so the output between two rekeys is at most the larger of the bound and one request.

use crate::drbg::{wipe, Drbg};

/// The output of one generator between two rekeys, in bytes (see the module comment).
pub const REKEY_BYTES: u64 = 16 * 1024;

/// One hart's generator.
pub struct HartRng {
    d: Drbg,
    /// Bytes given since the last rekey.
    out: u64,
    /// Times keyed (the first key counts), a diagnostic.
    keys: u64,
}

impl HartRng {
    /// A generator that is not keyed: its first [`HartRng::fill`] asks for a key.
    pub const fn new() -> HartRng {
        HartRng {
            d: Drbg::new(),
            out: 0,
            keys: 0,
        }
    }

    /// Bytes given since the last rekey.
    pub fn since_rekey(&self) -> u64 {
        self.out
    }

    /// How many times the generator was keyed (the first key included).
    pub fn keys(&self) -> u64 {
        self.keys
    }

    /// Fill `out` (at most `drbg::MAX_REQUEST`; longer is refused). Before the first output, and when this one would pass [`REKEY_BYTES`] since the last key,
    /// `rekey` is asked for 32 bytes of the pool's output, which are mixed into the key and wiped. `false` (nothing written) if `rekey` cannot give them (the pool
    /// is not keyed yet) or the request is too long.
    pub fn fill(&mut self, out: &mut [u8], rekey: impl FnOnce(&mut [u8; 32]) -> bool) -> bool {
        let len = out.len() as u64;
        if self.keys == 0 || self.out.saturating_add(len) > REKEY_BYTES {
            let mut key = [0u8; 32];
            let got = rekey(&mut key);
            if got {
                self.d.reseed(&key);
                self.out = 0;
                self.keys = self.keys.saturating_add(1);
            }
            wipe(&mut key);
            if !got && self.keys == 0 {
                return false;
            }
        }
        let ok = self.d.fill(out);
        if ok {
            self.out = self.out.saturating_add(len);
        }
        ok
    }
}

impl Default for HartRng {
    fn default() -> Self {
        Self::new()
    }
}
