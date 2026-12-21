//! Shared memory for the network data path (NET-SPEC 5.3): `netring::Mem` (`rt::ring`'s) over a mapped region, which
//! is `rt::ring::Mapping`; here are the header's 64-bit counters and byte fields. Included (`#[path]`) by `netdrv`, `netd`, `netsup` and the suite (`init/src/net_tests.rs` includes it from here).
#![allow(dead_code)]

use rt::ring::{Mapping, Mem};

/// The ring VMO is two pages.
const RING_BYTES: usize = 2 * 4096;

/// The ring VMO as mapped in this process.
#[derive(Clone, Copy)]
pub struct Shm {
    map: Mapping,
}

impl Shm {
    /// The ring VMO that is mapped at `base`.
    ///
    /// # Safety
    /// The two-page ring VMO is mapped read-write at `base` for as long as the value or a copy of it is used.
    pub unsafe fn at(base: usize) -> Shm {
        // SAFETY: the caller's contract is `Mapping::new`'s.
        let map = unsafe { Mapping::new(base, RING_BYTES) };
        Shm { map }
    }

    /// Read a 64-bit counter (two words, low first) from the control header.
    pub fn load64(&self, off: usize) -> u64 {
        u64::from(self.map.load(off)) | u64::from(self.map.load(off + 4)) << 32
    }

    /// Add to a 64-bit counter written by one process only (no atomic add across two words is needed).
    pub fn add64(&self, off: usize, n: u64) {
        self.store64(off, self.load64(off).wrapping_add(n));
    }

    pub fn store64(&self, off: usize, v: u64) {
        self.map.store(off, v as u32);
        self.map.store(off + 4, (v >> 32) as u32);
    }

    pub fn read_bytes(&self, off: usize, out: &mut [u8]) {
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: inside the mapped ring VMO (callers pass header offsets).
            *b = unsafe { core::ptr::read_volatile(self.map.byte(off + i)) };
        }
    }

    pub fn write_bytes(&self, off: usize, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            // SAFETY: as in `read_bytes`.
            unsafe { core::ptr::write_volatile(self.map.byte(off + i), *b) };
        }
    }

    pub fn count(&self, stat: usize) {
        self.add64(netring::ctl::STATS + 8 * stat, 1);
    }
}

impl Mem for Shm {
    fn load(&self, off: usize) -> u32 {
        self.map.load(off)
    }
    fn store(&self, off: usize, v: u32) {
        self.map.store(off, v)
    }
    fn fence(&self) {
        self.map.fence()
    }
}
