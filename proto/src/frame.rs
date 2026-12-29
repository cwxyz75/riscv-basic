//! The header-only reply of a server that cannot answer in full (FA5, moved here from `rt::service`): what a client of the server decodes as "the request
//! failed with this status". The service runtime cannot know a protocol's reply layout or its status codes (a reply's bytes are the server's), so a server
//! names them once, in `Core::new`. Every layout starts with the request's `txid:u32` and the `status:i32`. It is built **in a caller's array** (a refusal
//! is answered when memory is short), or, for a caller that wants it owned, in one reserved [`FVec`].

use abi::status::Status;
use falloc::{FVec, NoMemory};

/// The layout of the header-only reply of a protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// `proto::file`: `txid, status, a:u64 = 0, len:u32 = 0` (20 bytes); the protocol's `QUOTA` (-106) and the kernel's NO_MEMORY.
    File,
    /// `txid, status` and nothing else (8 bytes), kernel status codes (a test's server).
    Short,
    /// `proto::blk`: `txid, status` (8 bytes); the protocol's `NoMemory` (7) for either refusal.
    Blk,
    /// `proto::devmgr`: `txid, status` (8 bytes); the protocol's `Quota` (5) and `NoMemory` (7).
    Devmgr,
    /// `proto::net`: `txid, status` (8 bytes), the protocol's own codes (`QUOTA` 6, `NO_MEMORY` 17).
    Net,
    /// `proto::random`: `txid, status` (8 bytes); the protocol's `NO_MEMORY` (3) for either refusal.
    Random,
    /// `proto::memd`: `txid, status, len:u32 = 0` (12 bytes); `NO_ROOM` (3) for either refusal.
    Memd,
    /// `proto::launch`: `txid, status, version:u32, pid:u32` (16 bytes), kernel status codes.
    Launch,
    /// `proto::clock`: `txid, status`, and the time and its quality zero (24 bytes), kernel status codes (the client reads a negative status as the kernel's).
    Clock,
    /// `proto::unixrec`: `txid, status` (8 bytes); the protocol's `QUOTA` (4) and `NO_MEMORY` (3).
    Unix,
}

/// The longest header-only reply of any [`Frame`].
pub const FRAME_MAX: usize = 24;
const _: () = assert!(
    crate::file::REPLY_HEADER <= FRAME_MAX
        && crate::launch::REPLY_LEN <= FRAME_MAX
        && crate::clock::REPLY_LEN <= FRAME_MAX
        && crate::net::REPLY_HEADER <= FRAME_MAX
);

impl Frame {
    /// The bytes of the header-only reply of `txid` for the refusal `why` ([`Status::Quota`] or [`Status::NoMemory`]) in one reserved buffer, or `NoMemory`.
    pub fn refusal(self, txid: u32, why: Status) -> Result<FVec<u8>, NoMemory> {
        let mut out = [0u8; FRAME_MAX];
        let n = self.encode(txid, why, &mut out);
        FVec::try_from_slice(out.get(..n).unwrap_or(&[]))
    }

    /// The header-only reply of `txid` for the refusal `why` (QUOTA or NO_MEMORY), built in `out` (no allocation): its length.
    pub fn encode(self, txid: u32, why: Status, out: &mut [u8; FRAME_MAX]) -> usize {
        let quota = why == Status::Quota;
        let status = match self {
            Frame::File if quota => crate::file::status::QUOTA,
            Frame::Blk => crate::blk::Status::NoMemory as i32,
            Frame::Devmgr => {
                if quota {
                    crate::devmgr::Status::Quota as i32
                } else {
                    crate::devmgr::Status::NoMemory as i32
                }
            }
            Frame::Net => {
                if quota {
                    crate::net::status::QUOTA
                } else {
                    crate::net::status::NO_MEMORY
                }
            }
            Frame::Random => crate::random::status::NO_MEMORY,
            Frame::Unix if quota => crate::unixrec::status::QUOTA,
            Frame::Unix => crate::unixrec::status::NO_MEMORY,
            Frame::Memd => crate::memd::status::NO_ROOM,
            _ => why.code(),
        };
        *out = [0; FRAME_MAX];
        out[0..4].copy_from_slice(&txid.to_le_bytes());
        out[4..8].copy_from_slice(&status.to_le_bytes());
        match self {
            Frame::File => crate::file::REPLY_HEADER,
            Frame::Short
            | Frame::Blk
            | Frame::Devmgr
            | Frame::Net
            | Frame::Random
            | Frame::Unix => 8,
            Frame::Memd => 12,
            Frame::Launch => {
                out[8..16].copy_from_slice(&crate::launch::reply_bytes(txid, status)[8..16]);
                crate::launch::REPLY_LEN
            }
            Frame::Clock => crate::clock::REPLY_LEN,
        }
    }
}
