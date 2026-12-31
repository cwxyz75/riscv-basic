//! The thread's records of its handlers, waits and stream holds, **in its block** (OD513): no frame of the program's can write
//! over them, and nothing on a stack is ever followed. A stack gives one thing: an address, compared as a number.
//!
//! An entry is left by a **seen** exit (a return, a changed `pc`, `siglongjmp`), which [`cut`](Table::cut)s the table back to what
//! was there before, or it is **inferred** dead at a later push ([`Table::prune`]): the code that pushes stands below it on its stack,
//! or takes its very place. An inferred death only forgets: a stream the dead call held stays held.

use crate::levels::{Handler, Stack, Wait};

/// Entries of one kind.
pub const CAP: usize = 8;

/// Where the frame of an entry lies.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Key {
    pub stack: Stack,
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
}

/// Whether `e` is dead for code that stands at `sp` on `stack` and puts an entry at `at`.
pub fn dead(e: Key, stack: Stack, sp: u64, at: u64, fault: Fault) -> bool {
    if fault == Fault::NeverPrunes {
        return false;
    }
    // (the very place of a new entry: two live frames cannot have one address, on whatever stack. This is what keeps a return
    // from finding the entry of a frame long gone, on a stack of the program's own making too)
    if e.at == at && fault != Fault::KeepsSamePlace {
        return true;
    }
    if e.pinned || e.stack == Stack::Other {
        return false;
    }
    let margin = match fault {
        Fault::PrunesAbove => 8,
        Fault::PrunesOwnFrame => 2,
        _ => 0,
    };
    let same_stack = e.stack == stack && e.at < sp + margin;
    same_stack || e.stack == Stack::Alternate && stack != Stack::Alternate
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

/// A thread's tables.
#[derive(Clone, Copy, Debug)]
pub struct Tables {
    /// The handlers that something of the library's lies under (the others leave nothing to put back).
    pub handlers: Table<Handler>,
    pub waits: Table<Wait>,
    pub holds: Table<Hold>,
}

impl Tables {
    pub const NEW: Tables = Tables {
        handlers: Table::NEW,
        waits: Table::NEW,
        holds: Table::NEW,
    };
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
            stack: Stack::Own,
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
        let i = self.ids[..self.len].iter().position(|&x| x == id)?;
        self.vals[i].as_mut()
    }

    pub fn get(&self, id: u64) -> Option<T> {
        let i = self.ids[..self.len].iter().position(|&x| x == id)?;
        self.vals[i]
    }

    /// The newest entry whose frame is at `at` on `stack`.
    pub fn at(&self, stack: Stack, at: u64) -> Option<(u64, T)> {
        (0..self.len)
            .rev()
            .find(|&i| self.keys[i].stack == stack && self.keys[i].at == at)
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
    pub fn prune(&mut self, stack: Stack, sp: u64, at: u64, fault: Fault) -> Option<(u64, T)> {
        self.keep(|_, k| !dead(k, stack, sp, at, fault))
    }

    /// Add an entry, the newest. False: no room.
    #[must_use]
    pub fn push(&mut self, id: u64, key: Key, val: T) -> bool {
        if self.len == CAP {
            return false;
        }
        (self.ids[self.len], self.keys[self.len], self.vals[self.len]) = (id, key, Some(val));
        self.len += 1;
        true
    }

    /// Take out the entry `id`: its call has returned.
    pub fn remove(&mut self, id: u64) {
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
