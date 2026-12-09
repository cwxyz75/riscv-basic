//! What a thread owes before it runs on (T335 section 3 (5), slice E, OD285): the copy-on-write sync of the copies it logged, by the thread itself.
//!
//! A fault or a call that makes a page visible or replaces it in a VMO other mappings may reach (MM8) logs `(node, first, count)` in its family's copy
//! log with its own thread id (`aspace::CopyEntry`), and a fault that takes translations away from its own space leaves them to be flushed
//! (`AddressSpace::take_replaced`). The holder of the families notes both with the thread as the section ends (`Vmos::take_owed`). At the tail of
//! its call or fault the thread, and no other, takes **its own** entries out of each family it logged into (`Vmos::copy_sync_begin`) and walks each
//! over the VMO's list of mappings a space at a time (`mapwalk::MapperWalk`, node-major), then runs on. No thread can take another's entries, so a
//! thread that has synced knows that what it logged is gone from every space: no global flag and no lock over every space.
//!
//! [`Owed`] is the thread's record of that duty: the families it logged into (four in the record itself: a call touches at most two families and a
//! fault one, `pager_supply` source and destination being the most), more in a list whose room is made before the section that would need it
//! ([`Owed::room_for`]: a section that cannot have it refuses the change it would log, as when the log itself has no room, KT9), and whether its own
//! space owes a flush.

use alloc::vec::Vec;

/// The families a record holds in itself before it needs its list.
pub const INLINE_FAMILIES: usize = 4;
/// The free records `room_for` keeps: the families one section may hold at once.
const ROOM: usize = 2;

/// A family, as the record keeps it: any VMO id of it. A family's ids share their high 32 bits (its tag, `vmofam`), which is what tells two apart.
fn tag(id: u64) -> u64 {
    id >> 32
}

/// One thread's copy-sync duty (the module's comment). Kept with the thread (the kernel: on its hart while it runs, on its stack across a switch);
/// touched only by the thread itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Owed {
    inline: [u64; INLINE_FAMILIES],
    n: usize,
    more: Vec<u64>,
    own: bool,
    /// A section of the thread's call or fault left a VMO dying (`Vmos::take_left_dying`): the thread waits for the drain (`drain_dying`, which
    /// gives back every dying VMO's pages, its own among them) before it is back in user mode. Not part of [`Owed::is_pending`], which is the copy
    /// sync's: the return's tail asks [`Owed::drain_owed`] as well.
    drain: bool,
    /// The page a pager must supply that this thread's last call found absent (MM9), kept for the thread's own `pager_after_call` (MLK3, OD315 (4): the pager-need
    /// slots are per-thread state; no other thread can take it). The kernel counts the needs held (`vmofam::need_pending`), a hint for the one load after every call.
    need: Option<crate::aspace::PagerNeed>,
}

impl Owed {
    /// Nothing owed.
    pub const fn new() -> Owed {
        Owed {
            inline: [0; INLINE_FAMILIES],
            n: 0,
            more: Vec::new(),
            own: false,
            drain: false,
            need: None,
        }
    }

    /// This thread's call found a page absent that a pager must supply: kept for its `pager_after_call`. True when it replaced an earlier one.
    pub fn put_need(&mut self, need: crate::aspace::PagerNeed) -> bool {
        self.need.replace(need).is_some()
    }

    /// This thread's pager need, taken (the kernel keeps it for no other thread).
    pub fn take_need(&mut self) -> Option<crate::aspace::PagerNeed> {
        self.need.take()
    }

    /// Does the thread hold a pager need?
    pub fn has_need(&self) -> bool {
        self.need.is_some()
    }

    /// A section of the thread's left a VMO dying: the thread owes a wait for the drain (`drain`).
    pub fn owe_drain(&mut self) {
        self.drain = true;
    }

    /// Does the thread owe a wait for the drain?
    pub fn drain_owed(&self) -> bool {
        self.drain
    }

    /// Take the wait for the drain, if one is owed (the drain then runs until nothing is dying anywhere, or gives it back with `put_back_drain`).
    pub fn take_drain(&mut self) -> bool {
        core::mem::take(&mut self.drain)
    }

    /// A drain stopped with work left (its caller holds the big lock, `calls::drain_dying`): the wait goes back only if it was this thread's
    /// (`mine`, what `take_drain` answered). A bystander that drained for others under the big lock (a stopped thread's park, the collector) is
    /// not given a duty it never had, which would send its next hot call down the full return.
    pub fn put_back_drain(&mut self, mine: bool) {
        self.drain |= mine;
    }

    /// Does the thread owe anything (a family to sync, or a flush of its own space)? The one test on every return to user mode.
    pub fn is_pending(&self) -> bool {
        self.n != 0 || !self.more.is_empty() || self.own
    }

    /// Is the family of `id` recorded?
    pub fn has(&self, id: u64) -> bool {
        self.inline
            .iter()
            .take(self.n)
            .chain(self.more.iter())
            .any(|&f| tag(f) == tag(id))
    }

    /// How many families are recorded.
    pub fn families(&self) -> usize {
        self.n.saturating_add(self.more.len())
    }

    /// Make room to record the family of `id` without allocating (called as a section of it opens, before it may log). A section holds at most two
    /// families at once (`pager_supply`'s source and destination), so the room kept is two records beyond those made, whichever of the two is noted
    /// first. `Err`: there is no memory for it; the section must then refuse what it would log (`Vmos::refuse_logging`).
    pub fn room_for(&mut self, id: u64) -> Result<(), abi::status::Status> {
        if self.has(id) {
            return Ok(());
        }
        let inline_free = INLINE_FAMILIES.saturating_sub(self.n);
        let free = inline_free.saturating_add(self.more.capacity().saturating_sub(self.more.len()));
        if free >= ROOM {
            return Ok(());
        }
        // (`try_reserve` counts from the list's length: room for what the record itself cannot hold)
        self.more
            .try_reserve(ROOM.saturating_sub(inline_free))
            .map_err(|_| abi::status::Status::NoMemory)
    }

    /// The section of the family of `id` ended owing `(logged, replaced)` (`Vmos::take_owed`): record the family if it logged, the own space's
    /// flush if a fault took translations away. Allocates nothing when `room_for` was answered `Ok` for this family; with no room (not reached when
    /// the caller kept to that) the family is not recorded and the caller is told (`false`).
    pub fn note(&mut self, id: u64, (logged, replaced): (bool, bool)) -> bool {
        self.own |= replaced;
        if !logged || self.has(id) {
            return true;
        }
        if let Some(slot) = self.inline.get_mut(self.n) {
            *slot = id;
            self.n = self.n.saturating_add(1);
            return true;
        }
        if self.more.len() < self.more.capacity() {
            self.more.push(id);
            return true;
        }
        false
    }

    /// Take the flush of the thread's own space, if one is owed.
    pub fn take_own(&mut self) -> bool {
        core::mem::take(&mut self.own)
    }

    /// Take a family to sync (any VMO id of it), `None` when none is left. The thread syncs every entry of its own there before it takes the next.
    pub fn next_family(&mut self) -> Option<u64> {
        if let Some(f) = self.more.pop() {
            return Some(f);
        }
        let i = self.n.checked_sub(1)?;
        self.n = i;
        self.inline.get(i).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::Owed;

    /// The wait for a drain is the thread's that left the VMO dying: taken by the drain, put back only to its owner when the drain stops short; a
    /// bystander's drain under the big lock leaves it owing nothing (the Fable review of PR #893).
    #[test]
    fn the_wait_for_a_drain_goes_back_only_to_its_owner() {
        let mut owner = Owed::new();
        owner.owe_drain();
        assert!(owner.drain_owed());
        assert!(
            !owner.is_pending(),
            "the copy sync's test does not count it"
        );
        let mine = owner.take_drain();
        assert!(mine && !owner.drain_owed());
        owner.put_back_drain(mine);
        assert!(
            owner.drain_owed(),
            "an owner's drain that stops short owes it still"
        );

        let mut bystander = Owed::new();
        let mine = bystander.take_drain();
        assert!(!mine);
        bystander.put_back_drain(mine);
        assert!(
            !bystander.drain_owed(),
            "a bystander's drain leaves it owing nothing"
        );
        assert_eq!(bystander, Owed::new());
    }
}
