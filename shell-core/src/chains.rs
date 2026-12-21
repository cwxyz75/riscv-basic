//! The shell's tables of spawn chains (QDEF1): the spawn channel of each running program, keyed by its pid, and the programs that programs started
//! (`desc`), with the index of them by the chain's root. The shell keeps the handles and makes the system calls; this is the bookkeeping, so that a
//! lookup, a forget and the end of a chain cost the entries they touch and never a walk of every program (a `make -j` or `xargs -P` has hundreds).
//!
//! `steps` counts the entries this module visits, for the test that says so.

use core::cell::Cell;
use falloc::{FMap, FSet, NoMemory, Reserved};

/// The brokers (a payload `B` each, by the pid of the program they belong to) and the descendants (a payload `D` each, by pid, under the pid of the
/// chain's root).
pub struct Chains<B, D> {
    brokers: FMap<u32, B>,
    /// A descendant's pid to its root and payload.
    desc: FMap<u32, (u32, D)>,
    /// A root's pid to the pids of every descendant of its chain.
    desc_by_root: FMap<u32, FSet<u32>>,
    steps: Cell<u64>,
}

impl<B, D> Default for Chains<B, D> {
    fn default() -> Self {
        Chains::new()
    }
}

impl<B, D> Chains<B, D> {
    pub const fn new() -> Self {
        Chains {
            brokers: FMap::new(),
            desc: FMap::new(),
            desc_by_root: FMap::new(),
            steps: Cell::new(0),
        }
    }

    /// The entries visited so far (a broker found, a descendant looked up, forgotten or ended): the map's own work is not counted.
    pub fn steps(&self) -> u64 {
        self.steps.get()
    }

    fn step(&self) {
        self.steps.set(self.steps.get() + 1);
    }

    /// Add (or replace) the broker of `pid`; the broker it replaced. Room is made first: a refusal hands `b` back with the table as it was, for the caller to
    /// close what it holds.
    pub fn insert_broker(&mut self, pid: u32, b: B) -> Result<Option<B>, (NoMemory, B)> {
        self.step();
        if let Err(e) = self.brokers.reserve(1) {
            return Err((e, b));
        }
        Ok(kept(self.brokers.insert_reserved(pid, b)))
    }

    pub fn broker(&self, pid: u32) -> Option<&B> {
        self.step();
        self.brokers.get(&pid)
    }

    pub fn broker_mut(&mut self, pid: u32) -> Option<&mut B> {
        self.step();
        self.brokers.get_mut(&pid)
    }

    pub fn remove_broker(&mut self, pid: u32) -> Option<B> {
        self.step();
        self.brokers.remove(&pid)
    }

    pub fn has_brokers(&self) -> bool {
        !self.brokers.is_empty()
    }

    /// Record `id` as a descendant of `root`.
    /// Room is made first, in both tables: a refusal hands `d` back with the tables as they were.
    pub fn insert_desc(&mut self, id: u32, root: u32, d: D) -> Result<(), (NoMemory, D)> {
        self.step();
        let old = self.desc.get(&id).map(|(r, _)| *r);
        if let Err(e) = self.desc.reserve(1) {
            return Err((e, d));
        }
        if old == Some(root) {
            // (the same chain: only the payload changes, and the index is as it was)
            kept(self.desc.insert_reserved(id, (root, d)));
            return Ok(());
        }
        // a set for the root if it has none: made, with its room, before anything changes
        let mut fresh = None;
        match self.desc_by_root.get_mut(&root) {
            Some(set) => {
                if let Err(e) = set.reserve(1) {
                    return Err((e, d));
                }
            }
            None => {
                let mut set = FSet::new();
                if let Err(e) = set.reserve(1).and_then(|()| self.desc_by_root.reserve(1)) {
                    return Err((e, d));
                }
                fresh = Some(set);
            }
        }
        // (room is made: nothing below allocates)
        if let Some((old_root, _)) = kept(self.desc.insert_reserved(id, (root, d))) {
            self.unindex(id, old_root);
        }
        match fresh {
            Some(mut set) => {
                set.insert_reserved(id).reserved();
                kept(self.desc_by_root.insert_reserved(root, set));
            }
            None => {
                if let Some(set) = self.desc_by_root.get_mut(&root) {
                    set.insert_reserved(id).reserved();
                }
            }
        }
        Ok(())
    }

    pub fn desc(&self, id: u32) -> Option<&D> {
        self.step();
        self.desc.get(&id).map(|(_, d)| d)
    }

    /// The root of descendant `id`'s chain.
    pub fn root_of(&self, id: u32) -> Option<u32> {
        self.step();
        self.desc.get(&id).map(|(r, _)| *r)
    }

    /// Forget one descendant (it ended on its own): its payload, for the caller to close.
    pub fn forget_desc(&mut self, id: u32) -> Option<D> {
        self.step();
        let (root, d) = self.desc.remove(&id)?;
        self.unindex(id, root);
        Some(d)
    }

    fn unindex(&mut self, id: u32, root: u32) {
        if let Some(set) = self.desc_by_root.get_mut(&root) {
            set.remove(&id);
            if set.is_empty() {
                self.desc_by_root.remove(&root);
            }
        }
    }

    /// Does `root` have descendants (a chain to end)?
    pub fn has_chain(&self, root: u32) -> bool {
        self.desc_by_root.contains_key(&root)
    }

    /// The descendants of `root`, in pid order (the caller looks each one's broker up).
    pub fn chain(&self, root: u32) -> impl Iterator<Item = u32> + '_ {
        self.desc_by_root
            .get(&root)
            .into_iter()
            .flat_map(|s| s.iter().copied())
            .inspect(|_| self.step())
    }

    /// Take one descendant out of `root`'s chain, from both tables, with its payload (`None` when the chain is empty: the caller loops until then to end it).
    /// Exactly the descendants whose root is `root`. A release path: it allocates nothing, so a chain can always be ended.
    pub fn pop_chain(&mut self, root: u32) -> Option<(u32, D)> {
        loop {
            let set = self.desc_by_root.get_mut(&root)?;
            let Some(&id) = set.iter().next() else {
                self.desc_by_root.remove(&root);
                return None;
            };
            set.remove(&id);
            if set.is_empty() {
                self.desc_by_root.remove(&root);
            }
            self.step();
            if let Some((_, d)) = self.desc.remove(&id) {
                return Some((id, d));
            }
        }
    }

    /// Every descendant still held, for a shell that is going away (a walk, by design).
    pub fn desc_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.desc.keys().copied()
    }
}

/// The value an insert into reserved room returned (a debug build says if the room was not there).
fn kept<T>(r: Result<Option<T>, NoMemory>) -> Option<T> {
    debug_assert!(r.is_ok(), "an insert into reserved room found none");
    r.ok().flatten()
}
