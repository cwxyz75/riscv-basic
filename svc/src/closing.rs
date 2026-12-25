//! The renderings (or any object a server keeps for a client) whose **connection has closed** but which a client's handle may still hold (STR12).
//!
//! A server that charges a client for what it keeps learns that the last holder has gone from an event (the kernel's NO_HOLDERS) that arrives a little after
//! the close. A client that closes one and opens another at its limit must not be refused for want of that event. The server knows what it needs without a scan:
//! the connection that opened the object has closed. `Closing` holds those ids and nothing else (never every live object), so what a refusal looks at is the
//! closes since the objects were last looked at, whatever the number alive (the same rule as `memfsd`'s list of closed files).
use falloc::{FSet, FVec};

#[derive(Debug, Default)]
pub struct Closing {
    ids: FSet<u64>,
    visits: u64,
}

impl Closing {
    pub const fn new() -> Closing {
        Closing {
            ids: FSet::new(),
            visits: 0,
        }
    }

    /// The connection that opened object `id` has closed. A heap with no room for it forgets it: the object is then found by its event only.
    pub fn note(&mut self, id: u64) {
        let _ = self.ids.try_insert(id);
    }

    /// The object has been released by its event.
    pub fn forget(&mut self, id: u64) {
        self.ids.remove(&id);
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Objects looked at by `take_unheld` so far (for the tests that bound the work of a refusal).
    pub fn visits(&self) -> u64 {
        self.visits
    }

    /// Ask `unheld` of each noted id once; the ones it says nothing holds any more are taken off the list and returned (the caller releases them). The ones still held
    /// stay noted. An answer that cannot be listed for want of memory is left noted.
    pub fn take_unheld(&mut self, mut unheld: impl FnMut(u64) -> bool) -> FVec<u64> {
        let mut out = FVec::new();
        for &id in self.ids.iter() {
            self.visits += 1;
            if unheld(id) && out.try_push(id).is_err() {
                break;
            }
        }
        for id in out.iter() {
            self.ids.remove(id);
        }
        out
    }
}
