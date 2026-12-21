//! A relative path as a list of its components, for the two filesystem servers that walk by slices (`fsd`, `memfsd`).
//!
//! `proto::file::split_path` is an iterator over the path's own bytes: nothing is allocated. These servers' tree walk takes a slice, so
//! until they walk by iterator (FA6, FA7) the list is made here, with its room reserved first, and a heap that cannot hold it is `NO_MEMORY`.

use abi::status::Status;
use falloc::FVec;
use proto::file;

/// The validated components of `path` (as `split_path` checks them), or the file protocol's status for the path (`NO_MEMORY` when the list
/// does not fit the heap).
pub fn components(path: &[u8]) -> Result<FVec<&[u8]>, i32> {
    let parts = file::split_path(path).map_err(file::path_status)?;
    let mut list: FVec<&[u8]> =
        FVec::try_with_capacity(parts.len()).map_err(|_| Status::NoMemory.code())?;
    list.try_extend(parts)
        .map_err(|_| Status::NoMemory.code())?;
    Ok(list)
}
