//! The thread's records of its handlers, waits and stream holds, **in its block** (OD513): no frame of the program's can write
//! over them, and nothing on a stack is ever followed. A stack gives one thing: an address, compared as a number.
//!
//! An entry is left by a **seen** exit (a return, a changed `pc`, `siglongjmp`), which [`cut`](Table::cut)s the table back to what
//! was there before, or it is **inferred** dead at a later push ([`Table::prune`]): the code that pushes stands below it on its stack,
//! or takes its very place. An inferred death only forgets: a stream the dead call held stays held.

use crate::levels::{Handler, Stack, Wait};

/// Entries of one kind.
pub const CAP: usize = 8;

/// Where the frame of an entry lies. Which stack that is on is asked as a push looks at it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Key {
    pub at: u64,
    /// Never inferred dead (a context taken inside a library function that is no wait).
    pub pinned: bool,
}

/// A fault planted by the model's test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// Nothing is inferred dead.
    NeverPrunes,
    /// What lies a little above where the code stands goes too (a wrong depth).
    PrunesAbove,
    /// What lies in the pushing frame goes too.
    PrunesOwnFrame,
    /// A dead entry whose place the new one takes stays.
    KeepsSamePlace,
    /// A seen exit takes its own entry only.
    CutsOnlyItself,
    /// The pushing frame is taken to stand where its entry does.
    PrunesAtEntry,
    /// A write of the words cuts the waits that they do not name.
    WriteCutsWaits,
    /// A seen exit lets go of what was made since the handler it leaves was delivered, too.
    ReleasesNewer,
    /// A wait begun from the program's own code takes no outermost look.
    WaitKeeps,
    /// A stream call looks for dead entries only when there is no room.
    HoldsLookWhenFull,
    /// A thread is said to have nothing to look for while a stream's entry stands.
    ForgetsHolds,
}

/// Whether `e`, on `on`, is dead for code that stands at `sp` on `stack` and puts an entry at `at`.
pub fn dead(e: Key, on: Stack, stack: Stack, sp: u64, at: u64, fault: Fault) -> bool {
    if fault == Fault::NeverPrunes {
        return false;
    }
    // (the very place of a new entry: two live frames cannot have one address, on whatever stack. This is what keeps a return
    // from finding the entry of a frame long gone, on a stack of the program's own making too)
    if e.at == at && fault != Fault::KeepsSamePlace {
        return true;
    }
    if e.pinned || on == Stack::Other {
        return false;
    }
    let margin = match fault {
        Fault::PrunesAbove => 8,
        Fault::PrunesOwnFrame => 2,
        _ => 0,
    };
    let same_stack = on == stack && e.at < sp + margin;
    same_stack || on == Stack::Alternate && stack != Stack::Alternate
}

/// Entries in the order they were made: `ids` rise. Changed only by the thread with its depth raised, or by the signal thread
/// while the thread is stopped at depth 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Table<T> {
    len: usize,
    ids: [u64; CAP],
    keys: [Key; CAP],
    vals: [Option<T>; CAP],
}

/// A stream lock that a call under way has, or waits for (the library's `file::Hold`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Hold {
    pub file: usize,
    pub kind: u8,
    /// A take: it lifted the holder's mark, which it puts back. An input mark: what the stream's `reading` was before.
    pub was: bool,
    /// An input mark: the stream's `lifted` before it, which counts for the wait around this one.
    pub lifted: u32,
}

/// A thread's tables. The library and the model call the same [`prune`](Tables::prune), [`back_to`](Tables::back_to) and
/// [`jumped`](Tables::jumped), so that what is cut is decided here alone.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Tables<H = Handler, W = Wait, S = Hold> {
    /// The handlers that something of the library's lies under (the others leave nothing to put back).
    pub handlers: Table<H>,
    pub waits: Table<W>,
    pub holds: Table<S>,
}

impl<H: Copy, W: Copy, S: Copy> Default for Tables<H, W, S> {
    fn default() -> Self {
        Tables::NEW
    }
}

impl<H: Copy, W: Copy, S: Copy> Tables<H, W, S> {
    pub const NEW: Tables<H, W, S> = Tables {
        handlers: Table::NEW,
        waits: Table::NEW,
        holds: Table::NEW,
    };

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty() && self.waits.is_empty() && self.holds.is_empty()
    }

    /// An entry is about to be made at `at` (`u64::MAX`: none) by code that stands at `sp` on `stack`: what that shows to be dead
    /// goes, and nothing is released. `outermost`: the code is in no library call and no wait, and the answer is the oldest
    /// handler dropped, whose words say what lies under the code now; elsewhere handlers' entries wait for such a look, but one
    /// whose very place is taken.
    #[allow(clippy::too_many_arguments)]
    pub fn prune(
        &mut self,
        class: impl Fn(u64) -> Stack + Copy,
        stack: Stack,
        sp: u64,
        at: u64,
        outermost: bool,
        fault: Fault,
    ) -> Option<H> {
        let sp = if fault == Fault::PrunesAtEntry && at != u64::MAX {
            at
        } else {
            sp
        };
        self.holds.prune(class, stack, sp, at, fault);
        self.waits.prune(class, stack, sp, at, fault);
        if outermost {
            return self
                .handlers
                .prune(class, stack, sp, at, fault)
                .map(|x| x.1);
        }
        if fault != Fault::KeepsSamePlace {
            if let Some((id, _)) = self.handlers.at(at) {
                self.handlers.remove(id);
            }
        }
        None
    }

    /// [`prune`](Tables::prune) for a wait's entry. `program`: the wait is begun by the program's own code, with no library entry
    /// made on the way, so this is its outermost look.
    #[allow(clippy::too_many_arguments)]
    pub fn prune_for_wait(
        &mut self,
        class: impl Fn(u64) -> Stack + Copy,
        stack: Stack,
        sp: u64,
        at: u64,
        program: bool,
        fault: Fault,
    ) -> Option<H> {
        let outermost = program && fault != Fault::WaitKeeps;
        self.prune(class, stack, sp, at, outermost, fault)
    }

    /// An entry is about to be made at `at` for a stream: a look, if any stream's entry stands. Not only when there is no
    /// room: dead ones would fill the table where nothing but their places shows them dead, and a live call after them would
    /// then not be entered.
    pub fn prune_for_hold(
        &mut self,
        class: impl Fn(u64) -> Stack + Copy,
        stack: Stack,
        sp: u64,
        at: u64,
        fault: Fault,
    ) {
        if self.holds.is_empty() || fault == Fault::HoldsLookWhenFull && !self.holds.is_full() {
            return;
        }
        self.prune(class, stack, sp, at, false, fault);
    }

    /// Whether the thread need not look at all at its next call: nothing is entered, of any kind. (A handler's or a wait's
    /// entry is what brings a look; a dead stream's entry left beside them must still be found.)
    pub fn nothing_to_look_for(&self, fault: Fault) -> bool {
        self.handlers.is_empty()
            && self.waits.is_empty()
            && (self.holds.is_empty() || fault == Fault::ForgetsHolds)
    }

    /// The newest hold that a seen exit lets go of, which goes back to words whose newest hold was `to` out of a handler that
    /// was delivered when `upto` was the newest (0: out of none): made after `to` and **not after `upto`**. What was made since
    /// that delivery is of no call that the exit is seen to leave (a handler's own calls are over, or another of the program's
    /// threads made them), and stays held.
    pub fn release(&self, to: u64, upto: u64, fault: Fault) -> Option<(u64, S)> {
        let upto = if fault == Fault::ReleasesNewer {
            u64::MAX
        } else {
            upto
        };
        (0..self.holds.len())
            .rev()
            .filter_map(|i| self.holds.entry(i))
            .find(|&(id, _, _)| id > to && id <= upto)
            .map(|(id, _, hold)| (id, hold))
    }

    /// The words are written, and name `top` as the newest handler (a seen exit's releases are the caller's; **no hold is cut**
    /// here: one is forgotten only where it is let go or inferred gone). **No wait is cut**: one that is live may not be named yet, or any more.
    pub fn back_to(&mut self, top: u64, wait: u64, fault: Fault) {
        self.handlers.cut(top, fault, |_, _| {});
        if fault == Fault::WriteCutsWaits {
            self.waits.cut(top.max(wait), Fault::None, |_, _| {});
        }
    }

    /// A `siglongjmp` to code at `sp` on `stack` whose words name `top` and the wait `wait`: the waits that the jump leaves go,
    /// those newer than the words and below the code gone to on its stack, or on a stack of the program's that the jump comes
    /// away from, and what is dead from there. (**Not by age alone**: a wait that the words do not name yet may be live above a
    /// handler that does both ends of the jump.)
    pub fn jumped(
        &mut self,
        class: impl Fn(u64) -> Stack + Copy,
        stack: Stack,
        sp: u64,
        top: u64,
        wait: u64,
        fault: Fault,
    ) {
        for i in (0..self.waits.len()).rev() {
            let Some((id, key, _)) = self.waits.entry(i) else {
                continue;
            };
            let on = class(key.at);
            let below = on == stack && key.at < sp || on == Stack::Other && stack == Stack::Own;
            if id > top.max(wait) && below || dead(key, on, stack, sp, u64::MAX, fault) {
                self.waits.remove(id);
                if fault == Fault::CutsOnlyItself {
                    break;
                }
            }
        }
    }
}

/// Whether the walk of `exit` and `fflush(NULL)` passes a stream that is marked as waited on for input: only one with nothing
/// buffered (or that will write no more). A mark that a jump nobody saw left set drops no output this way.
pub fn walk_passes(marked: bool, buffered: bool, failed: bool) -> bool {
    marked && (!buffered || failed)
}

impl<T: Copy> Default for Table<T> {
    fn default() -> Self {
        Table::NEW
    }
}

impl<T: Copy> Table<T> {
    pub const NEW: Table<T> = Table {
        len: 0,
        ids: [0; CAP],
        keys: [Key {
            at: 0,
            pinned: false,
        }; CAP],
        vals: [None; CAP],
    };

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The `i`th, the oldest first.
    pub fn entry(&self, i: usize) -> Option<(u64, Key, T)> {
        (i < self.len)
            .then(|| self.vals[i].map(|v| (self.ids[i], self.keys[i], v)))
            .flatten()
    }

    pub fn entry_mut(&mut self, id: u64) -> Option<&mut T> {
        // (the newest first: a call looks for its own)
        let i = self.ids[..self.len].iter().rposition(|&x| x == id)?;
        self.vals[i].as_mut()
    }

    // (the newest is looked at in place: it is the one a call that returns asks for, and this is on every stream call's path)
    #[inline]
    pub fn get(&self, id: u64) -> Option<T> {
        match self.len.checked_sub(1) {
            Some(i) if i < CAP && self.ids[i] == id => self.vals[i],
            _ => self.find(id),
        }
    }

    #[inline(never)]
    fn find(&self, id: u64) -> Option<T> {
        let i = self.ids[..self.len].iter().rposition(|&x| x == id)?;
        self.vals[i]
    }

    pub fn is_full(&self) -> bool {
        self.len == CAP
    }

    /// The newest entry whose frame is at `at` (no two live ones share a place).
    pub fn at(&self, at: u64) -> Option<(u64, T)> {
        (0..self.len)
            .rev()
            .find(|&i| self.keys[i].at == at)
            .and_then(|i| self.vals[i].map(|v| (self.ids[i], v)))
    }

    /// The newest entry's id, 0: none.
    pub fn newest(&self) -> u64 {
        self.len.checked_sub(1).map_or(0, |i| self.ids[i])
    }

    fn keep(&mut self, mut keep: impl FnMut(u64, Key) -> bool) -> Option<(u64, T)> {
        let (mut n, mut oldest) = (0, None);
        for i in 0..self.len {
            if keep(self.ids[i], self.keys[i]) {
                (self.ids[n], self.keys[n], self.vals[n]) =
                    (self.ids[i], self.keys[i], self.vals[i]);
                n += 1;
            } else if oldest.is_none() {
                oldest = self.vals[i].map(|v| (self.ids[i], v));
            }
        }
        // (cleared, so that equal tables compare equal)
        for i in n..self.len {
            (self.ids[i], self.keys[i], self.vals[i]) = (0, Key::default(), None);
        }
        self.len = n;
        oldest
    }

    /// Drop what is dead for code at `sp` on `stack` that stands to put an entry at `at`. The oldest dropped, whose words are
    /// those from before all that is gone.
    pub fn prune(
        &mut self,
        class: impl Fn(u64) -> Stack,
        stack: Stack,
        sp: u64,
        at: u64,
        fault: Fault,
    ) -> Option<(u64, T)> {
        if self.len == 0 {
            return None;
        }
        self.keep(|_, k| !dead(k, class(k.at), stack, sp, at, fault))
    }

    /// Add an entry, the newest. False: no room.
    #[must_use]
    #[inline]
    pub fn push(&mut self, id: u64, key: Key, val: T) -> bool {
        // (the length looked at once: every stream call of a threaded program comes here)
        let i = self.len;
        if i >= CAP {
            return false;
        }
        (self.ids[i], self.keys[i], self.vals[i]) = (id, key, Some(val));
        self.len = i + 1;
        true
    }

    /// Take out the entry `id`: its call has returned.
    #[inline(always)]
    pub fn remove(&mut self, id: u64) {
        // (the newest, as it is for a call that returns)
        match self.len.checked_sub(1) {
            Some(i) if i < CAP && self.ids[i] == id => {
                (self.ids[i], self.keys[i], self.vals[i]) = (0, Key::default(), None);
                self.len = i;
            }
            _ => self.remove_under(id),
        }
    }

    #[inline(never)]
    fn remove_under(&mut self, id: u64) {
        self.keep(|x, _| x != id);
    }

    /// A seen exit back to when `upto` was the newest: what was made since is handed to `gone`, the newest first, and dropped.
    pub fn cut(&mut self, upto: u64, fault: Fault, mut gone: impl FnMut(u64, T)) {
        while self.len > 0 && self.ids[self.len - 1] > upto {
            let i = self.len - 1;
            if let Some(v) = self.vals[i] {
                gone(self.ids[i], v);
            }
            (self.ids[i], self.keys[i], self.vals[i]) = (0, Key::default(), None);
            self.len = i;
            if fault == Fault::CutsOnlyItself {
                break;
            }
        }
    }
}
