//! The level NO_HOLDERS of a file's maker (STR7, OD396; KERNEL-V1-SPEC amendment of 2026-12-20, item 7).
//!
//! A file VMO counts the holders outside its maker (`FileRec::outside`, under the VMO's family's lock). The maker's own object shows the level `NO_HOLDERS` while the count is 0. The count and
//! the level are under two locks (the family's `VMO` and the object's `OBJ`, which is taken first and may not be taken under the other), so the level is **settled**: under the maker's `OBJ`, the
//! count is read (a section of the family, inside the take) and the level is made to match. Whoever changes the count towards 0 leaves a note (`Vmos::file_note`, answered by the memory
//! worker) and whoever raises it from 0 (`vmo_create_view`, the only call that can: every other holder is made from a view, which is itself one) settles itself, after its own section. So the
//! last to change the count has a settle that follows its change, and a settle reads the count under `OBJ`: the level ends true to the count however they interleave (`tests/holders_loom.rs`).
//! **The claim** (STR15: `pager_create_vmo` with FILE and `vmo_create_maker`, the only places a file gets a maker) is one more participant: it sets `server` and reads the count in one section of the
//! family, under the new maker's `OBJ`, and settles from that count ([`claim`]).

use crate::ipc::vmo_obj;

/// Bring the flags of the file's maker's object (`vmo_obj`) in line with the count `outside` reads (read now, under the object's `OBJ`: `None` is a file that is gone, which leaves the level as it is).
/// `from_note` is the memory worker's settle, which a note asked for. Whether the flags changed.
///
/// Negative control `fault-holders-no-recheck` (`holders_loom` must fail with it): a settle that a note asked for raises the level without reading the count, so a view made since the last
/// end leaves the level up while it holds the file.
pub fn settle(flags: &mut u8, outside: impl FnOnce() -> Option<u32>, from_note: bool) -> bool {
    if *flags & vmo_obj::SERVER == 0 {
        return false;
    }
    let zero = if cfg!(feature = "fault-holders-no-recheck") && from_note {
        true
    } else {
        match outside() {
            Some(n) => n == 0,
            None => return false,
        }
    };
    let up = *flags & vmo_obj::NO_HOLDERS != 0;
    if zero == up {
        return false;
    }
    if zero {
        *flags |= vmo_obj::NO_HOLDERS;
    } else {
        *flags &= !vmo_obj::NO_HOLDERS;
    }
    true
}

/// The claim of a file by the object whose flags are `flags` (STR15): SERVER is set, and the level is made to match `outside`, **the count the claim's own section of the family read** (the same section
/// that set `server`, `Vmos::file_claim`), under the object's `OBJ`. A claim that comes before a view's section settles to the count the view then raises; one that comes after has the view settle
/// it. Whether the flags changed.
///
/// Negative control `fault-holders-claim-no-read` (`holders_loom` must fail with it): the claim raises the level without using the count, so a view that came first leaves it up over the view.
pub fn claim(flags: &mut u8, outside: u32) -> bool {
    *flags |= vmo_obj::SERVER;
    let n = if cfg!(feature = "fault-holders-claim-no-read") {
        0
    } else {
        outside
    };
    settle(flags, || Some(n), false)
}
