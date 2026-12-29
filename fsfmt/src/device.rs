//! The block device the format sits on: whole 4 KiB blocks, addressed by block number.

use falloc::{FBox, FVec, OrAbort};

pub const BLOCK: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevError {
    /// A block number beyond the device.
    Range,
    /// The device reported an I/O error.
    Io,
}

pub trait Device {
    /// Number of blocks.
    fn blocks(&self) -> u64;
    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError>;
    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError>;
    /// Everything written so far is durable before this returns (a write barrier).
    fn flush(&mut self) -> Result<(), DevError>;
    /// A hint that these blocks will be read soon: a device with a cache may start on them. A device without one does nothing.
    fn prefetch(&mut self, _addrs: &[u64]) {}
    /// The caller is about to do something that running its whole operation again would not undo (a transaction has been kept, a
    /// reply is to be sent). `false`: it must not, because a read it made was not answered and the operation is to be run again
    /// (`doofs::bcache`, SIO3). A device that always answers says `true`.
    fn commit_point(&mut self) -> bool {
        true
    }
    /// A read of the operation under way was not answered: whatever it concludes is wrong, and it is run again.
    fn missed(&self) -> bool {
        false
    }
}

impl<D: Device + ?Sized> Device for &mut D {
    fn blocks(&self) -> u64 {
        (**self).blocks()
    }
    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        (**self).read(addr, buf)
    }
    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        (**self).write(addr, data)
    }
    fn flush(&mut self) -> Result<(), DevError> {
        (**self).flush()
    }
    fn prefetch(&mut self, addrs: &[u64]) {
        (**self).prefetch(addrs)
    }
    fn commit_point(&mut self) -> bool {
        (**self).commit_point()
    }
    fn missed(&self) -> bool {
        (**self).missed()
    }
}

/// A device in memory. A block never written reads as zeros. It is the host's and the tests' device (no daemon makes one): making one and copying one abort if refused.
pub struct MemDevice {
    blocks: FVec<Option<FBox<[u8; BLOCK]>>>,
    /// Counts, for tests.
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
}

impl Clone for MemDevice {
    fn clone(&self) -> MemDevice {
        let mut d = MemDevice::new(self.blocks.len() as u64);
        for (to, from) in d.blocks.iter_mut().zip(&self.blocks) {
            if let Some(b) = from {
                *to = Some(FBox::try_new(**b).or_abort("a memory device's block"));
            }
        }
        (d.reads, d.writes, d.flushes) = (self.reads, self.writes, self.flushes);
        d
    }
}

impl MemDevice {
    pub fn new(blocks: u64) -> MemDevice {
        let mut v = FVec::new();
        v.try_extend((0..blocks).map(|_| None))
            .or_abort("a memory device");
        MemDevice {
            blocks: v,
            reads: 0,
            writes: 0,
            flushes: 0,
        }
    }

    /// The bytes of a block as stored (test hook: flip a bit, look at a block).
    pub fn raw(&self, addr: u64) -> Option<&[u8; BLOCK]> {
        self.blocks.get(addr as usize)?.as_deref()
    }

    pub fn raw_mut(&mut self, addr: u64) -> Option<&mut [u8; BLOCK]> {
        let slot = self.blocks.get_mut(addr as usize)?;
        if slot.is_none() {
            *slot = Some(FBox::try_new([0; BLOCK]).ok()?);
        }
        slot.as_deref_mut()
    }
}

impl Device for MemDevice {
    fn blocks(&self) -> u64 {
        self.blocks.len() as u64
    }

    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        self.reads += 1;
        match self.blocks.get(addr as usize).ok_or(DevError::Range)? {
            Some(b) => buf.copy_from_slice(&**b),
            None => buf.fill(0),
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DevError> {
        self.flushes += 1;
        Ok(())
    }

    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        self.writes += 1;
        if addr >= self.blocks.len() as u64 {
            return Err(DevError::Range);
        }
        // (a block the device cannot hold is a failed write)
        self.raw_mut(addr)
            .ok_or(DevError::Io)?
            .copy_from_slice(data);
        Ok(())
    }
}
