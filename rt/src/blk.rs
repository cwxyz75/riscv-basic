//! A client of the block protocol (`proto::blk`) as an `fsfmt::Device`: a filesystem's 4 KiB blocks over one channel to a
//! block driver, through the pipelined client (`rt::pipeline`). `Device` is synchronous, so one request is outstanding and each
//! call waits for it: it ends with the reply or with the driver's death, never by a deadline (the driver bounds its own wait for
//! the device). The driver is lent no priority (OD380). Any failure of the channel or the driver is an I/O error: the filesystem
//! above never retries (FS-SPEC section 3).

extern crate alloc;

use crate::pipeline::{Backend, Event};
use alloc::vec::Vec;
use fsfmt::{DevError, Device, BLOCK};
use proto::blk::{self, Op, Status, SECTOR};

/// Sectors in one filesystem block.
const PER_BLOCK: u32 = (BLOCK / SECTOR) as u32;

pub struct BlkDevice {
    driver: Backend<()>,
    blocks: u64,
    read_only: bool,
}

/// The largest reply of the driver.
const REPLY_MAX: usize = blk::REPLY_HEADER + blk::MAX_IO_SECTORS as usize * SECTOR;

impl BlkDevice {
    /// Ask the driver on `ch` for its size and take the device over (the channel is the caller's no longer).
    pub fn open(ch: u64) -> Option<BlkDevice> {
        let mut d = BlkDevice {
            driver: Backend::new(ch, 1, REPLY_MAX),
            blocks: 0,
            read_only: false,
        };
        let (st, body) = d.call(Op::Info).ok()?;
        if st != Status::Ok {
            return None;
        }
        let info = blk::decode_info(&body)?;
        if info.sector_size as usize != SECTOR {
            return None;
        }
        d.blocks = info.sectors / u64::from(PER_BLOCK);
        d.read_only = info.read_only;
        Some(d)
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The channel, to hand the device back (or close it).
    pub fn channel(&self) -> u64 {
        self.driver.channel()
    }

    fn call(&mut self, op: Op<'_>) -> Result<(Status, Vec<u8>), DevError> {
        self.driver
            .submit((), |txid| blk::Request { txid, op }.encode())
            .map_err(|_| DevError::Io)?;
        let Some(Event::Reply { bytes, handles, .. }) = self.driver.wait_next() else {
            return Err(DevError::Io);
        };
        // (the protocol has no handles)
        for h in handles {
            crate::sys::handle_close(h);
        }
        let Some((_, status, body)) = blk::decode_reply(&bytes) else {
            return Err(DevError::Io);
        };
        Ok((status, body.to_vec()))
    }
}

impl Device for BlkDevice {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        if addr >= self.blocks {
            return Err(DevError::Range);
        }
        let (st, body) = self.call(Op::Read {
            sector: addr * u64::from(PER_BLOCK),
            count: PER_BLOCK,
        })?;
        if st != Status::Ok || body.len() != BLOCK {
            return Err(DevError::Io);
        }
        buf.copy_from_slice(&body);
        Ok(())
    }

    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        if addr >= self.blocks {
            return Err(DevError::Range);
        }
        let (st, _) = self.call(Op::Write {
            sector: addr * u64::from(PER_BLOCK),
            count: PER_BLOCK,
            data,
        })?;
        if st == Status::Ok {
            Ok(())
        } else {
            Err(DevError::Io)
        }
    }

    fn flush(&mut self) -> Result<(), DevError> {
        let (st, _) = self.call(Op::Flush)?;
        if st == Status::Ok {
            Ok(())
        } else {
            Err(DevError::Io)
        }
    }
}
