//! SGN4: which thread a process signal goes to, with no walk over the threads: for each signal, the threads that had it unblocked. A thread is
//! listed when it first unblocks a signal and taken off lazily, when a choice finds it blocked, so a mask that goes up and down costs no work
//! here; a choice costs what it removes, which an earlier listing paid for.
//!
//! Every entry a registered thread can have is reserved when it is registered, so a mask change allocates nothing.

use falloc::{FMap, NoMemory};

const SIGNALS: usize = 64;

/// The lists. The threads are named by the caller's numbers; the caller keeps each thread's own set of listed signals.
pub struct Choose {
    listed: FMap<(u8, usize), ()>,
    registered: usize,
}

impl Default for Choose {
    fn default() -> Self {
        Self::new()
    }
}

fn each(mut set: u64, mut f: impl FnMut(u8)) {
    while set != 0 {
        f(set.trailing_zeros() as u8 + 1);
        set &= set - 1;
    }
}

impl Choose {
    pub const fn new() -> Self {
        Choose {
            listed: FMap::new(),
            registered: 0,
        }
    }

    /// Room for every list of one more thread.
    pub fn register(&mut self, _thread: usize) -> Result<(), NoMemory> {
        let entries = (self.registered + 1) * SIGNALS;
        self.listed.fit_for(entries)?;
        self.registered += 1;
        Ok(())
    }

    /// The thread has gone: `listed` is what it was listed for.
    pub fn unregister(&mut self, thread: usize, listed: u64) {
        each(listed, |s| {
            self.listed.remove(&(s, thread));
        });
        self.registered = self.registered.saturating_sub(1);
        self.listed.lower_for(self.registered * SIGNALS);
    }

    /// List a registered thread for the signals of `set` (those it is not listed for yet).
    pub fn list(&mut self, thread: usize, set: u64) {
        each(set, |s| {
            // (room was made at registration)
            let _ = self.listed.insert_reserved((s, thread), ());
        });
    }

    /// A thread that has `signal` unblocked, by `open`; one that does not is taken off the list (`open` is where the caller forgets it).
    pub fn pick(&mut self, signal: u32, mut open: impl FnMut(usize) -> bool) -> Option<usize> {
        let s = signal as u8;
        loop {
            let t = self.listed.range((s, 0)..=(s, usize::MAX)).next()?.0 .1;
            if open(t) {
                return Some(t);
            }
            self.listed.remove(&(s, t));
        }
    }
}
