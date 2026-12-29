//! A set of block numbers below a volume's size, as a bitmap (FA7): all its room is had when it is made, so that taking, giving back, ending and
//! rolling back a transaction allocate nothing. A second bitmap, one bit per word of the first, lets the set be drained in the time of its members
//! and not of the volume.

use falloc::{FVec, NoMemory};

#[derive(Debug)]
pub(crate) struct BlockSet {
    bits: FVec<u64>,
    /// Bit `w` is set if word `w` of `bits` may be non-zero (every non-zero word has its bit).
    sum: FVec<u64>,
    len: u64,
}

impl BlockSet {
    /// An empty set of blocks below `blocks`.
    pub fn try_new(blocks: u64) -> Result<BlockSet, NoMemory> {
        let words = usize::try_from(blocks.div_ceil(64)).map_err(|_| NoMemory)?;
        let mut bits = FVec::new();
        bits.try_resize(words, 0)?;
        let mut sum = FVec::new();
        sum.try_resize(words.div_ceil(64), 0)?;
        Ok(BlockSet { bits, sum, len: 0 })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn contains(&self, a: u64) -> bool {
        self.bits
            .get((a / 64) as usize)
            .is_some_and(|w| w >> (a % 64) & 1 != 0)
    }

    /// Add `a` (a block at or past the set's size is not kept: no caller has one).
    pub fn insert(&mut self, a: u64) {
        let i = (a / 64) as usize;
        let Some(w) = self.bits.get_mut(i) else {
            debug_assert!(false, "block {a} is past the set");
            return;
        };
        if *w >> (a % 64) & 1 == 0 {
            *w |= 1 << (a % 64);
            self.len += 1;
            if let Some(s) = self.sum.get_mut(i / 64) {
                *s |= 1 << (i % 64);
            }
        }
    }

    /// Take `a` out; says whether it was in.
    pub fn remove(&mut self, a: u64) -> bool {
        if !self.contains(a) {
            return false;
        }
        if let Some(w) = self.bits.get_mut((a / 64) as usize) {
            *w &= !(1 << (a % 64));
            self.len -= 1;
        }
        true
    }

    /// Empty the set, handing each member to `f`, the highest first (a list that is popped hands out the lowest first).
    pub fn drain(&mut self, mut f: impl FnMut(u64)) {
        for si in (0..self.sum.len()).rev() {
            let mut s = core::mem::take(&mut self.sum[si]);
            while s != 0 {
                let b = 63 - s.leading_zeros() as usize;
                s &= !(1 << b);
                let wi = si * 64 + b;
                let mut w = core::mem::take(&mut self.bits[wi]);
                while w != 0 {
                    let bit = 63 - w.leading_zeros() as u64;
                    w &= !(1 << bit);
                    f(wi as u64 * 64 + bit);
                }
            }
        }
        self.len = 0;
    }
}
