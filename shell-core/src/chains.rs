//! The shell's tables of spawn chains (QDEF1): the spawn channel of each running program, keyed by its pid, and the programs that programs started
//! (`desc`), with the index of them by the chain's root. The shell keeps the handles and makes the system calls; this is the bookkeeping, so that a
//! lookup, a forget and the end of a chain cost the entries they touch and never a walk of every program (a `make -j` or `xargs -P` has hundreds).
//!
//! `steps` counts the entries this module visits, for the test that says so.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::cell::Cell;

/// The brokers (a payload `B` each, by the pid of the program they belong to) and the descendants (a payload `D` each, by pid, under the pid of the
/// chain's root).
pub struct Chains<B, D> {
    brokers: BTreeMap<u32, B>,
    /// A descendant's pid to its root and payload.
    desc: BTreeMap<u32, (u32, D)>,
    /// A root's pid to the pids of every descendant of its chain.
    desc_by_root: BTreeMap<u32, BTreeSet<u32>>,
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
            brokers: BTreeMap::new(),
            desc: BTreeMap::new(),
            desc_by_root: BTreeMap::new(),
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

    pub fn insert_broker(&mut self, pid: u32, b: B) -> Option<B> {
        self.step();
        self.brokers.insert(pid, b)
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
    pub fn insert_desc(&mut self, id: u32, root: u32, d: D) {
        self.step();
        if let Some((old_root, _)) = self.desc.insert(id, (root, d)) {
            self.unindex(id, old_root);
        }
        self.desc_by_root.entry(root).or_default().insert(id);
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

    /// End the chain of `root`: every descendant, removed from both tables, each with its payload. Exactly the descendants whose root is `root`.
    pub fn end_chain(&mut self, root: u32) -> Vec<(u32, D)> {
        let Some(ids) = self.desc_by_root.remove(&root) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            self.step();
            if let Some((_, d)) = self.desc.remove(&id) {
                out.push((id, d));
            }
        }
        out
    }

    /// Every descendant still held, for a shell that is going away (a walk, by design).
    pub fn desc_ids(&self) -> Vec<u32> {
        self.desc.keys().copied().collect()
    }
}
