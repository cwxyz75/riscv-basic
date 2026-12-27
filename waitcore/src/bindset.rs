//! The bindings of a set of waits to a port that outlives them (EPL1, OD280): an epoll set, and the port a thread keeps for `poll` and
//! `select`. Each entry (an id of the caller's) says which objects and signals it wants watched; [`Bindings::set`] binds and unbinds only
//! the difference, so an entry that wants what it wanted costs nothing. Pure: the port is two closures (`tests/bindset.rs` runs it against
//! a reference).

use crate::Bound;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// One thing to watch: the signals of an object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Watch {
    pub object: u64,
    pub mask: u32,
    /// Bind it edge-triggered **whatever the registration is** (the owner of the watch says so: a record's change bits, whose commits must each be a packet). Never inferred from the
    /// mask: bits 24 to 31 are the user signals, which other objects use for other things, and those stay as the registration has them.
    pub edge: bool,
}

/// No room for a binding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NoRoom;

/// The first key that is never given to a binding (the caller's own keys start here).
pub const OWN_KEYS: u64 = 1 << 62;

pub struct Bindings<I> {
    /// The next key: never given twice, so a packet of a binding that has gone names nothing.
    next: u64,
    keys: BTreeMap<u64, I>,
    of: BTreeMap<I, Vec<(Watch, u64)>>,
}

impl<I: Ord + Copy> Bindings<I> {
    pub const fn new() -> Self {
        Bindings {
            next: 1,
            keys: BTreeMap::new(),
            of: BTreeMap::new(),
        }
    }

    /// Make entry `id`'s bindings those of `want`: what it has and no longer wants is unbound, what it wants and has not is bound
    /// under a new key, the rest is left as it is. An object that cannot be bound (its handle has gone) is left out. On [`NoRoom`]
    /// what was bound stays bound.
    pub fn set(
        &mut self,
        id: I,
        want: &[Watch],
        mut bind: impl FnMut(u64, Watch) -> Bound,
        mut unbind: impl FnMut(u64),
    ) -> Result<(), NoRoom> {
        let mut have = self.of.remove(&id).unwrap_or_default();
        have.retain(|&(w, key)| {
            let keep = want.contains(&w);
            if !keep {
                unbind(key);
                self.keys.remove(&key);
            }
            keep
        });
        let mut result = Ok(());
        for &w in want {
            if w.mask == 0 || have.iter().any(|h| h.0 == w) {
                continue;
            }
            let key = self.next;
            match bind(key, w) {
                Bound::Ok => {
                    self.next += 1;
                    self.keys.insert(key, id);
                    have.push((w, key));
                }
                Bound::Gone => {}
                Bound::NoRoom => {
                    result = Err(NoRoom);
                    break;
                }
            }
        }
        if !have.is_empty() {
            self.of.insert(id, have);
        }
        result
    }

    /// Unbind everything of `id`.
    pub fn remove(&mut self, id: I, mut unbind: impl FnMut(u64)) {
        for (_, key) in self.of.remove(&id).unwrap_or_default() {
            unbind(key);
            self.keys.remove(&key);
        }
    }

    /// Whose binding `key` is (nobody's: it has gone).
    pub fn owner(&self, key: u64) -> Option<I> {
        self.keys.get(&key).copied()
    }

    /// Forget every binding without unbinding (the port has gone).
    pub fn forget(&mut self) {
        self.keys.clear();
        self.of.clear();
    }
}

impl<I: Ord + Copy> Default for Bindings<I> {
    fn default() -> Self {
        Self::new()
    }
}
