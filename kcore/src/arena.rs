//! The kernel heap's early-boot arena (T271 PR B; KERNEL-V1-SPEC 4.2: the allocator "has no fixed window and no boot region beyond what
//! early boot needs before frames exist"): a bump allocator over a fixed region, serving the allocations made before the frame allocator
//! and the job ledger exist (the device tree's parse, the memory map, the frame database's range lists). It hands out blocks in address
//! order and never reuses one: a free into it is counted, not taken back, so its high-water mark is everything early boot ever asked for
//! and the region can be sized to that, with a margin, by measurement (`used` after boot). Pure arithmetic over offsets; the kernel keeps
//! one under the heap's lock and says where the region is.

/// The arena: see the module comment.
#[derive(Debug, Clone, Copy)]
pub struct Arena {
    cap: usize,
    next: usize,
    frees: usize,
    freed_bytes: usize,
    refused: usize,
}

impl Arena {
    /// An empty arena of `cap` bytes.
    pub const fn new(cap: usize) -> Arena {
        Arena {
            cap,
            next: 0,
            frees: 0,
            freed_bytes: 0,
            refused: 0,
        }
    }

    /// A block of `size` bytes at an address (`base` plus the offset returned) aligned to `align`, past every block handed out before.
    /// `None` (nothing changes but the count of refusals) if `align` is not a power of two or the block would not fit in the region.
    pub fn take(&mut self, base: usize, size: usize, align: usize) -> Option<usize> {
        let got = (|| {
            if !align.is_power_of_two() {
                return None;
            }
            let at = base.checked_add(self.next)?;
            let pad = at.wrapping_neg() & align.wrapping_sub(1);
            let offset = self.next.checked_add(pad)?;
            let end = offset.checked_add(size.max(1))?;
            base.checked_add(end)?;
            (end <= self.cap).then_some((offset, end))
        })();
        match got {
            Some((offset, end)) => {
                self.next = end;
                Some(offset)
            }
            None => {
                self.refused = self.refused.saturating_add(1);
                None
            }
        }
    }

    /// A block of `size` bytes is freed: counted, never reused.
    pub fn give(&mut self, size: usize) {
        self.frees = self.frees.saturating_add(1);
        self.freed_bytes = self.freed_bytes.saturating_add(size);
    }

    /// Is the offset inside the region?
    pub fn holds(&self, offset: usize) -> bool {
        offset < self.cap
    }

    /// Bytes handed out so far, padding included: the high-water mark (it never falls).
    pub fn used(&self) -> usize {
        self.next
    }

    /// The region's size.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Frees counted, and their bytes.
    pub fn frees(&self) -> (usize, usize) {
        (self.frees, self.freed_bytes)
    }

    /// Requests refused (a region too small for early boot: the kernel stops with the allocation error).
    pub fn refused(&self) -> usize {
        self.refused
    }
}
