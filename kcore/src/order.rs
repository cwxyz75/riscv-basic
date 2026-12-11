//! The host tests' lock-order oracle for the object locks (OSP4 part 2, SCHED-SMP-SPEC 3.3): `OBJ` and `PORTQ` come before the address space (`AS`), the
//! VMO families (`VMO`), a job's own lock (`JOB`), the IOMMU (`IOMMU`) and the frame database (`FRAME`), so no slot lock may be taken while one of those is
//! held; and each of those comes before the next ([`check_take`]).
//!
//! The kernel's order checker sees every take (`klock`'s `Machine::acquired`), but only in a boot. On the host the code that stands for those locks
//! marks them here (`hold`, `section_hold`): a job's lock (`kcore::stdcells::StdJobLocks`), a memory section's family and frame database
//! (`kcore::vmofam::Single`, `Families`) and a call's address space (`ksys`). The host stores of slots (`kcore::stdcells`, and `klock`'s store with no
//! machine hooks) ask [`check_slot`] at every take, which panics if this thread holds any of them: the host suites find a slot taken under a lock
//! that comes after it, as the boot's checker would.
//!
//! Without the feature `std-cells`, or under loom and shuttle (whose threads are not OS threads), every function here does nothing.

/// The classes after `OBJ` and `PORTQ` that the host marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    As = 0,
    Vmo = 1,
    /// A job's own lock (`JOB`, LGS3: one instance per job, never two held).
    Job = 2,
    /// A device domain's own lock (`IODOM`, ODV4: one per domain, never two held; the host's directory of cells, `kcore::iodomain::HostDir`).
    Iodom = 3,
    /// The IOMMU unit and its registers (`kcore::iodomain::UnitAt`).
    Iommu = 4,
    Frame = 5,
}

#[allow(dead_code)] // (the host build's tables only)
const KINDS: usize = 6;

#[cfg(all(feature = "std-cells", not(any(loom, shuttle))))]
mod imp {
    extern crate std;
    use super::{After, KINDS};
    use core::cell::Cell;

    std::thread_local! {
        /// How many holds of each class this thread has: those of a closure or a guard (`hold`) and the one of the open section (`section_hold`).
        static HELD: [Cell<u32>; KINDS] = const { [const { Cell::new(0) }; KINDS] };
        static SECTION: [Cell<bool>; KINDS] = const { [const { Cell::new(false) }; KINDS] };
        /// The slot locks this thread has taken (`check_slot`): a host test's count of the takes a call makes (`slot_takes`).
        static SLOT_TAKES: Cell<u64> = const { Cell::new(0) };
        /// The stretches of a caller's `HT` this thread has opened (`ht_take`), and the interrupt table's holds (`AIA`) it is inside (`aia_hold`): ODV3's counts.
        static HT_TAKES: Cell<u64> = const { Cell::new(0) };
        static AIA_HELD: Cell<u32> = const { Cell::new(0) };
        static AIA_TAKES: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn ht_take() -> bool {
        HT_TAKES.with(|n| n.set(n.get().wrapping_add(1)));
        AIA_HELD.with(Cell::get) == 0
    }

    pub(super) fn ht_takes() -> u64 {
        HT_TAKES.with(Cell::get)
    }

    pub(super) fn aia(up: bool) {
        AIA_HELD.with(|n| {
            n.set(if up {
                n.get().saturating_add(1)
            } else {
                n.get().saturating_sub(1)
            })
        });
        if up {
            AIA_TAKES.with(|n| n.set(n.get().wrapping_add(1)));
        }
    }

    pub(super) fn aia_takes() -> u64 {
        AIA_TAKES.with(Cell::get)
    }

    pub(super) fn count_slot() {
        SLOT_TAKES.with(|n| n.set(n.get().wrapping_add(1)));
    }

    pub(super) fn slot_takes() -> u64 {
        SLOT_TAKES.with(Cell::get)
    }

    pub(super) fn add(c: After, up: bool) {
        HELD.with(|h| {
            if let Some(x) = h.get(c as usize) {
                x.set(if up {
                    x.get().saturating_add(1)
                } else {
                    x.get().saturating_sub(1)
                });
            }
        });
    }

    pub(super) fn section(c: After, on: bool) {
        SECTION.with(|s| {
            if let Some(x) = s.get(c as usize) {
                x.set(on);
            }
        });
    }

    pub(super) fn held_after(after: After) -> Option<After> {
        let all = [
            After::As,
            After::Vmo,
            After::Job,
            After::Iodom,
            After::Iommu,
            After::Frame,
        ];
        all.into_iter()
            .filter(|&c| c as usize > after as usize)
            .find(|&c| {
                HELD.with(|h| h.get(c as usize).is_some_and(|x| x.get() > 0))
                    || SECTION.with(|s| s.get(c as usize).is_some_and(Cell::get))
            })
    }

    pub(super) fn holds(c: After) -> bool {
        HELD.with(|h| h.get(c as usize).is_some_and(|x| x.get() > 0))
            || SECTION.with(|s| s.get(c as usize).is_some_and(Cell::get))
    }

    pub(super) fn held() -> Option<After> {
        let all = [
            After::As,
            After::Vmo,
            After::Job,
            After::Iodom,
            After::Iommu,
            After::Frame,
        ];
        all.into_iter().find(|&c| {
            HELD.with(|h| h.get(c as usize).is_some_and(|x| x.get() > 0))
                || SECTION.with(|s| s.get(c as usize).is_some_and(Cell::get))
        })
    }
}

#[cfg(not(all(feature = "std-cells", not(any(loom, shuttle)))))]
mod imp {
    use super::After;
    pub(super) fn count_slot() {}
    pub(super) fn slot_takes() -> u64 {
        0
    }
    pub(super) fn ht_take() -> bool {
        true
    }
    pub(super) fn ht_takes() -> u64 {
        0
    }
    pub(super) fn aia(_up: bool) {}
    pub(super) fn aia_takes() -> u64 {
        0
    }
    pub(super) fn add(_c: After, _up: bool) {}
    pub(super) fn section(_c: After, _on: bool) {}
    pub(super) fn holds(_c: After) -> bool {
        false
    }
    pub(super) fn held() -> Option<After> {
        None
    }
    pub(super) fn held_after(_after: After) -> Option<After> {
        None
    }
}

/// A hold of class `c` for as long as the guard lives.
#[must_use]
pub struct Hold(After);

impl Drop for Hold {
    fn drop(&mut self) {
        imp::add(self.0, false);
    }
}

/// This thread holds `c` until the guard goes.
pub fn hold(c: After) -> Hold {
    imp::add(c, true);
    Hold(c)
}

/// Run `f` holding `c`.
pub fn holding<R>(c: After, f: impl FnOnce() -> R) -> R {
    let _h = hold(c);
    f()
}

/// The open memory section holds `c` (the kernel's session keeps a family and the frame database to its end): until `section_end`.
pub fn section_hold(c: After) {
    imp::section(c, true);
}

/// The open memory section ends: its family and frame database are let go. An address space is not the section's (`AS` comes before the
/// memory locks and is let go by its own holder: `section_clear`).
pub fn section_end() {
    for c in [After::Vmo, After::Job, After::Frame] {
        imp::section(c, false);
    }
}

/// The section's hold of `c` alone ends (an address space let go between two reaches of user memory).
pub fn section_clear(c: After) {
    imp::section(c, false);
}

/// The slot locks (`OBJ`, `PORTQ`) this thread has taken so far (host builds with `std-cells`; 0 otherwise): a test takes the difference over a call to
/// see how many times the call took an object's lock (OD322: a handle's duplicate and close look at the object once each).
pub fn slot_takes() -> u64 {
    imp::slot_takes()
}

/// A caller's `HT` is taken for a stretch (`ksys::Handles::with_table_mut`, host builds with `std-cells`): counted, and a panic when this thread is inside a hold
/// of the interrupt table (`AIA`) or holds a class after `OBJ` (ODV3, H4: a handle is never made under `AIA`; `HT` comes before `OBJ` and everything after it).
#[track_caller]
#[allow(clippy::panic)] // INVARIANT: host tests only: the order violation the panic reports
pub fn ht_take() {
    if !imp::ht_take() {
        panic!("a caller's HT taken inside a hold of the interrupt table (AIA): ODV3, H4");
    }
    if let Some(h) = imp::held() {
        panic!("a caller's HT taken while this thread holds {h:?}, which comes after it");
    }
}

/// The stretches of `HT` this thread has opened so far (host builds with `std-cells`; 0 otherwise).
pub fn ht_takes() -> u64 {
    imp::ht_takes()
}

/// A hold of the interrupt table (`AIA`) for as long as the guard lives (the host's interrupt sections, `IoEnv::irq`).
#[must_use]
pub struct AiaHold(());

impl Drop for AiaHold {
    fn drop(&mut self) {
        imp::aia(false);
    }
}

/// This thread holds the interrupt table (`AIA`) until the guard goes.
pub fn aia_hold() -> AiaHold {
    imp::aia(true);
    AiaHold(())
}

/// The holds of the interrupt table this thread has taken so far (host builds with `std-cells`; 0 otherwise).
pub fn aia_takes() -> u64 {
    imp::aia_takes()
}

/// The class after `OBJ` this thread holds, if any.
pub fn held() -> Option<After> {
    imp::held()
}

/// A lock of class `c` is about to be taken: panics when this thread holds a class after it (host builds with `std-cells` only).
#[track_caller]
#[allow(clippy::panic)] // INVARIANT: host tests only: a lock taken under a later class is the order violation the panic reports
pub fn check_take(c: After) {
    if let Some(h) = imp::held_after(c) {
        panic!("{c:?} taken while this thread holds {h:?}, which comes after it (OSP4 part 2, ODV4: AS, VMO, JOB, IODOM, IOMMU, FRAME)");
    }
}

/// The job ledger's gate is about to be entered (it has `JOB`'s place in the order): panics, as [`check_take`], when this thread holds a class after
/// it, unless it is inside the gate (or holds a job's lock) already. The kernel's gate nests and checks the order at its outermost entry alone
/// (`kmem::ledger_gate`): an entry inside an open one is no take, as a memory section's later reaches of the ledger with `FRAME` held since the first.
#[track_caller]
pub fn check_gate() {
    if !imp::holds(After::Job) {
        check_take(After::Job);
    }
}

/// A slot lock (`OBJ`, or a port's `PORTQ`) is about to be taken: panics when this thread holds a lock that comes after it (host builds with
/// `std-cells` only; nothing otherwise).
#[track_caller]
#[allow(clippy::panic)] // INVARIANT: host tests only: a slot taken under a later class is the order violation the panic reports
pub fn check_slot() {
    imp::count_slot();
    if let Some(c) = imp::held() {
        panic!("a slot lock (OBJ) taken while this thread holds {c:?}, which comes after it (OSP4 part 2: OBJ before AS, VMO, JOB and FRAME)");
    }
}
