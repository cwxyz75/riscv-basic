//! The lookups a `fork` makes for each region of the address space (LLIM4, OD408): searches over sorted slices, not scans. The C library
//! builds the slices before the child is made (they allocate), and `fork` and `fork_child_fix` call these as pure functions, so that their
//! cost is a host test's: for `R` regions they are `R` binary searches, where they were `R` scans.
//!
//! A [`Meter`] counts the comparisons a lookup makes; `()` is the meter that counts nothing (and costs nothing).

use crate::{Kind, Piece};
use alloc::vec::Vec;

/// Counts the comparisons of a lookup.
pub trait Meter {
    fn tick(&mut self);
}

impl Meter for () {
    #[inline(always)]
    fn tick(&mut self) {}
}

impl Meter for u64 {
    #[inline(always)]
    fn tick(&mut self) {
        *self += 1;
    }
}

/// The index of the first element of the sorted slice `n` long for which `before(i)` is false (`before` is true for a prefix).
fn partition<M: Meter>(n: usize, m: &mut M, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        m.tick();
        if before(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Is `base` the base of a chunk of shared descriptions? `chunks` is the sorted list of their bases.
pub fn is_chunk<M: Meter>(chunks: &[u64], base: u64, m: &mut M) -> bool {
    base != 0 && {
        let i = partition(chunks.len(), m, |i| chunks[i] < base);
        i < chunks.len() && chunks[i] == base
    }
}

/// The piece that holds address `at`; `pieces` are in address order and do not overlap.
pub fn piece_at<'a, M: Meter>(pieces: &'a [Piece], at: u64, m: &mut M) -> Option<&'a Piece> {
    let i = partition(pieces.len(), m, |i| pieces[i].base as u64 <= at);
    let p = pieces.get(i.checked_sub(1)?)?;
    (at < (p.base + p.len) as u64).then_some(p)
}

/// The anonymous private VMOs of `pieces`, each once, in VMO order, with whether any piece of it is committed: what `fork` makes a child VMO
/// for. `None` when the room for them is refused (nothing is made).
pub fn private_vmos(pieces: &[Piece]) -> Option<Vec<(u64, bool)>> {
    let mut all: Vec<(u64, bool)> = Vec::new();
    all.try_reserve_exact(pieces.len()).ok()?;
    all.extend(
        pieces
            .iter()
            .filter(|p| matches!(p.kind, Kind::Anon { shared: false }) && p.vmo != 0)
            .map(|p| (p.vmo, p.committed)),
    );
    all.sort_unstable();
    // (a run of one VMO: committed if any of its pieces is, which sorts last)
    let mut out = 0;
    for i in 0..all.len() {
        if out > 0 && all[out - 1].0 == all[i].0 {
            all[out - 1].1 |= all[i].1;
        } else {
            all[out] = all[i];
            out += 1;
        }
    }
    all.truncate(out);
    Some(all)
}

/// The child's VMO for the parent's `vmo` in `made`, sorted by the parent's VMO (0 when there is none).
pub fn made_for<M: Meter>(made: &[(u64, u64)], vmo: u64, m: &mut M) -> u64 {
    let i = partition(made.len(), m, |i| made[i].0 < vmo);
    match made.get(i) {
        Some(&(old, new)) if old == vmo => new,
        _ => 0,
    }
}

/// The child's VMO that replaces the parent's `vmo` in `remap` (the same table as `made`), if any; never for the VMO 0 (no handle).
pub fn remapped<M: Meter>(remap: &[(u64, u64)], vmo: u64, m: &mut M) -> Option<u64> {
    if vmo == 0 {
        return None;
    }
    match made_for(remap, vmo, m) {
        0 => None,
        new => Some(new),
    }
}

/// The `errno` of a status a memory call of a `fork` was refused with (NR13). QUOTA is the job's limit: EAGAIN, as POSIX says of `fork`. NO_MEMORY is
/// ENOMEM, and so are NOT_SUPPORTED (a SNAPSHOT of a LARGE VMO, T318, OD245: a large-page mapping has no child, so a private one cannot be copied: the
/// fork has no memory for it; a shared one is cloned `SHARE` and never gets here) and TOO_BIG. ACCESS_DENIED is EACCES and INTERRUPTED EINTR. Any
/// other status is a defect of the request or of the child's state, EINVAL: never EAGAIN, which tells the caller to try again.
pub fn mem_errno(status: i32) -> i32 {
    use abi::status::Status;
    match Status::from_code(status) {
        Some(Status::Quota) => 11,
        Some(Status::NoMemory) | Some(Status::TooBig) | Some(Status::NotSupported) => 12,
        Some(Status::AccessDenied) => 13,
        Some(Status::Interrupted) => 4,
        _ => 22,
    }
}
