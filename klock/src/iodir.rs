//! The directory of device-domain cells (ODV4): the memory `kcore::iodomain::Io` finds a domain's cell in with no lock.
//!
//! **Layout.** Slot `s` has its cell in chunk `s / 64`, at index `s % 64`; a chunk is 64 cells (`kcore::iodomain::CHUNK`), each a generation and the domain
//! under its own `Spin` of class `Iodom` (instance `s`). The top array holds each chunk's address, stored once with `Release` by `iodomain_create`'s first hold
//! (under `IOMMU`: one writer at a time) and read with `Acquire` by any hart; a chunk is never freed, so a reader's `&DomainCell` stays good for as long as the
//! directory lives (the kernel's for ever). This is the shape of `htdir` for handle tables, without the epoch: nothing is ever taken back.

use crate::{Class, Guard, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use kcore::iodomain::{DomDir, DomLock, DomSlot, DomainCell, CHUNK, MAX_SLOTS};

/// One slot's cell as the kernel keeps it.
pub type Cell<M> = DomainCell<Spin<DomSlot, M>>;

/// The directory (see the module comment).
pub struct Dir<M: Machine> {
    top: Box<[AtomicUsize]>,
    _m: core::marker::PhantomData<fn() -> M>,
}

impl<M: Machine> Dir<M> {
    /// A directory for [`MAX_SLOTS`] slots, no chunk made. `None` without memory (the top array, 8 KiB).
    pub fn new() -> Option<Dir<M>> {
        let n = (MAX_SLOTS / CHUNK) as usize;
        let mut v = Vec::new();
        v.try_reserve_exact(n).ok()?;
        v.resize_with(n, || AtomicUsize::new(0));
        Some(Dir {
            top: v.into_boxed_slice(),
            _m: core::marker::PhantomData,
        })
    }

    /// The chunks made (`debug_stat`'s look: a statistic).
    pub fn chunks(&self) -> usize {
        self.top
            .iter()
            .filter(|w| w.load(Ordering::Acquire) != 0)
            .count()
    }
}

impl<M: Machine> DomLock for Spin<DomSlot, M> {
    type Guard<'a>
        = Guard<'a, DomSlot, M>
    where
        Self: 'a;
    fn lock(&self) -> Self::Guard<'_> {
        Spin::lock(self)
    }
}

impl<M: Machine> DomDir for Dir<M> {
    type L = Spin<DomSlot, M>;

    fn cell(&self, s: u32) -> Option<&Cell<M>> {
        let at = self.top.get((s / CHUNK) as usize)?.load(Ordering::Acquire);
        if at == 0 {
            return None;
        }
        let k = (s % CHUNK) as usize;
        // SAFETY: `at` is the address of a chunk of `CHUNK` cells that `publish` made from a boxed slice and leaked (never freed, never moved), stored with
        // `Release` after the cells were written and loaded here with `Acquire`; `k` is below `CHUNK`, so the cell is inside the chunk; the reference is
        // shared (`&`), and everything mutable in a cell is an atomic or behind its `Spin`.
        Some(unsafe { &*(at as *const Cell<M>).add(k) })
    }

    fn publish(&self, s: u32) -> bool {
        let Some(w) = self.top.get((s / CHUNK) as usize) else {
            return false;
        };
        if w.load(Ordering::Acquire) != 0 {
            return true;
        }
        let first = (s / CHUNK).saturating_mul(CHUNK);
        let mut v: Vec<Cell<M>> = Vec::new();
        if v.try_reserve_exact(CHUNK as usize).is_err() {
            return false;
        }
        for k in 0..CHUNK {
            v.push(DomainCell::new(Spin::new(
                Class::Iodom,
                first.saturating_add(k),
                DomSlot::empty(),
            )));
        }
        let chunk: Box<[Cell<M>]> = v.into_boxed_slice();
        // (one writer at a time: the caller holds `IOMMU`. Leaked for good: a reader's reference outlives any section)
        let at = Box::into_raw(chunk) as *mut Cell<M> as usize;
        w.store(at, Ordering::Release);
        true
    }
}
