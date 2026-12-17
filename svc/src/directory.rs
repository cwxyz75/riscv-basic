//! The service directory's pure logic (slice SD, SD-SPEC.md): names, the listeners behind them, stale
//! entries, and **views**. A view is a capability-style attenuation: the set of names a connection to the
//! directory may see. Hidden names are indistinguishable from names that do not exist, a view can only be
//! narrowed, and handing a program a view is the grant.
//!
//! Generic over the listener `L` (the runtime stores a channel handle; the model tests store a number).

use crate::{AccountId, Accounts, Refuse, Room};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Unbounded};
use core::sync::atomic::{AtomicU64, Ordering};

/// The longest service name: a file name's (`names::MAX_NAME`, Linux's 255), so that `vol-<name>` and every name the file servers
/// accept can be published. There is no limit on how many names a directory keeps: each is charged to whoever published it (below).
pub const MAX_NAME: usize = names::MAX_NAME;

/// What an entry costs besides its name, as held bytes: its share of the two maps (by name and by listener) and its listener
/// field. The name itself is kept twice (the key of each map), so a published name is charged `2 * name.len() + NAME_ENTRY_BYTES`.
pub const NAME_ENTRY_BYTES: usize = 64;

/// What a published name is charged to its payer, in held bytes.
pub fn entry_bytes(name: &[u8]) -> u32 {
    u32::try_from(2 * name.len() + NAME_ENTRY_BYTES).unwrap_or(u32::MAX)
}

/// Is `name` something that can be published? Non-empty, at most [`MAX_NAME`] bytes, printable ASCII without `/` or space
/// (names are path components under `/svc`, matched exactly).
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.iter().all(|&b| (0x21..0x7f).contains(&b) && b != b'/')
}

/// Why a lookup did not produce a listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// No such name (or not in the view: the same answer).
    NotFound,
    /// The name is published but its service is gone (its listener closed); try again later, the service
    /// may be restarting. The directory queues nothing.
    Unavailable,
}

/// The names a connection may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// `None`: every name (the directory's own full connection).
    names: Option<BTreeSet<Vec<u8>>>,
    /// What the set costs the connection that asked for it, in held bytes (`entry_bytes` counted once: the set holds each name once, so
    /// its length plus [`NAME_ENTRY_BYTES`] a name).
    bytes: u32,
}

impl View {
    pub fn all() -> View {
        View {
            names: None,
            bytes: 0,
        }
    }

    pub fn allows(&self, name: &[u8]) -> bool {
        self.names.as_ref().is_none_or(|n| n.contains(name))
    }

    /// A narrower view with exactly `names`; every one must already be allowed (`Invalid` otherwise: a view
    /// cannot grant what its parent could not use) and valid.
    pub fn restrict(&self, names: &[&[u8]]) -> Result<View, Refuse> {
        self.restrict_in(names, &mut crate::Always)
    }

    /// [`View::restrict`], asking `room` for what the names cost (each name's length and its entry, counted whether or not it repeats) before the
    /// set is built, so a heap that cannot hold it answers `NoMemory` and builds nothing (SV1).
    pub fn restrict_in(&self, names: &[&[u8]], room: &mut impl Room) -> Result<View, Refuse> {
        let mut upper = 0usize;
        for &n in names {
            if !valid_name(n) || !self.allows(n) {
                return Err(Refuse::Invalid);
            }
            upper = upper.saturating_add(n.len() + NAME_ENTRY_BYTES);
        }
        // (the names' bytes, and the set's nodes: a set is built from empty, every node but the root holds at least five names, so it has at
        // most two a leaf's worth of five names, and one insert's chain beyond them)
        let nodes = (names.len() / 5 + 1)
            .saturating_mul(2)
            .saturating_add(crate::chain_count(names.len()));
        if !room.room(upper)
            || !crate::ask_nodes(&mut *room, core::mem::size_of::<Vec<u8>>(), nodes)
        {
            return Err(Refuse::NoMemory);
        }
        let mut set = BTreeSet::new();
        let mut bytes = 0u64;
        for &n in names {
            if !valid_name(n) || !self.allows(n) {
                return Err(Refuse::Invalid);
            }
            if set.insert(n.to_vec()) {
                bytes += (n.len() + NAME_ENTRY_BYTES) as u64;
            }
        }
        Ok(View {
            names: Some(set),
            bytes: u32::try_from(bytes).unwrap_or(u32::MAX),
        })
    }

    /// Is this the unrestricted view?
    pub fn is_all(&self) -> bool {
        self.names.is_none()
    }

    /// The held bytes the connection that owns this view is charged: the sum of its names' lengths plus 64 a name (0 for the full view).
    pub fn bytes(&self) -> u32 {
        self.bytes
    }
}

struct Entry<L> {
    listener: L,
    stale: bool,
    /// The account charged for the entry, and what it was charged (`entry_bytes`).
    payer: AccountId,
    bytes: u32,
}

/// A name that went away (unpublished, or replaced by a republish): its listener, for the runtime to close, and the account that had been
/// charged for it, **already credited**. The caller ends that account if nothing else keeps it (`Core::release_held` does both for bytes it
/// has not credited yet; here the credit is done, so `Core::reap_account` is the call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gone<L> {
    pub listener: L,
    pub payer: AccountId,
}

/// The published names.
pub struct Directory<L> {
    entries: BTreeMap<Vec<u8>, Entry<L>>,
    /// The name each listener is published under (a handle is in one entry): a closed listener is found here, not by a walk.
    by_listener: BTreeMap<L, Vec<u8>>,
    /// Entries visited by `list_after` and the listener lookup (a count for the tests that bound them).
    steps: AtomicU64,
}

impl<L: Ord + Copy> Default for Directory<L> {
    fn default() -> Self {
        Self::new()
    }
}

impl<L: Ord + Copy> Directory<L> {
    pub fn new() -> Directory<L> {
        Directory {
            entries: BTreeMap::new(),
            by_listener: BTreeMap::new(),
            steps: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries visited by `list_after` and `mark_stale_listener` so far.
    pub fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }

    fn visit(&self, n: u64) {
        self.steps.fetch_add(n, Ordering::Relaxed);
    }

    /// Publish `name`, charged to `payer` as held bytes (`entry_bytes`). A name whose service is alive is `Invalid` to take (no hijacking;
    /// unpublish first); a *stale* name is replaced, the old payer credited and the new one charged, and the old listener returned for
    /// the runtime to close. `Quota` if the payer's chain cannot hold the charge, `NoMemory` if `room` says the heap cannot grow by it;
    /// a refusal changes nothing. There is no limit on the names a directory keeps beyond what its payers may hold.
    pub fn publish(
        &mut self,
        name: &[u8],
        listener: L,
        payer: AccountId,
        accounts: &mut Accounts,
        room: &mut impl Room,
    ) -> Result<Option<Gone<L>>, Refuse> {
        if !valid_name(name) {
            return Err(Refuse::Invalid);
        }
        let bytes = entry_bytes(name);
        match self.entries.get(name) {
            Some(e) if !e.stale => Err(Refuse::Invalid),
            Some(e) => {
                // (the entry stays, so the maps do not grow: only the charge moves. The old charge is given back first, so a payer under the same
                // ancestor is not refused for room the old charge is about to free, and put back if the new one is refused)
                let (old_payer, old_bytes) = (e.payer, e.bytes);
                // (the name's copy and a node of the index by listener may be allocated: asked before anything changes)
                if !room.room(name.len())
                    || !crate::tree_ask(
                        &mut *room,
                        core::mem::size_of::<L>() + core::mem::size_of::<Vec<u8>>(),
                        self.by_listener.len(),
                    )
                {
                    return Err(Refuse::NoMemory);
                }
                accounts.release_held(old_payer, old_bytes);
                if let Err(e) = accounts.charge_held(payer, bytes) {
                    // (the old charge always fits back: it was just released)
                    let _ = accounts.charge_held(old_payer, old_bytes);
                    return Err(e);
                }
                let e = self.entries.get_mut(name).expect("the entry was just seen");
                let old = core::mem::replace(&mut e.listener, listener);
                e.stale = false;
                e.payer = payer;
                e.bytes = bytes;
                self.by_listener.remove(&old);
                self.by_listener.insert(listener, name.to_vec());
                Ok(Some(Gone {
                    listener: old,
                    payer: old_payer,
                }))
            }
            None => {
                accounts.can_charge_held(payer, bytes)?;
                // (the name's bytes, and the nodes the two maps may split)
                if !room.room(bytes as usize)
                    || !crate::tree_ask(
                        &mut *room,
                        core::mem::size_of::<Vec<u8>>() + core::mem::size_of::<Entry<L>>(),
                        self.entries.len(),
                    )
                    || !crate::tree_ask(
                        &mut *room,
                        core::mem::size_of::<L>() + core::mem::size_of::<Vec<u8>>(),
                        self.by_listener.len(),
                    )
                {
                    return Err(Refuse::NoMemory);
                }
                accounts.charge_held(payer, bytes)?;
                self.entries.insert(
                    name.to_vec(),
                    Entry {
                        listener,
                        stale: false,
                        payer,
                        bytes,
                    },
                );
                self.by_listener.insert(listener, name.to_vec());
                Ok(None)
            }
        }
    }

    /// Remove a name, crediting its payer and returning its listener to close.
    pub fn unpublish(&mut self, name: &[u8], accounts: &mut Accounts) -> Option<Gone<L>> {
        let e = self.entries.remove(name)?;
        self.by_listener.remove(&e.listener);
        accounts.release_held(e.payer, e.bytes);
        Some(Gone {
            listener: e.listener,
            payer: e.payer,
        })
    }

    /// The service behind `name` is gone: later lookups say `Unavailable` until it is republished.
    pub fn mark_stale(&mut self, name: &[u8]) {
        if let Some(e) = self.entries.get_mut(name) {
            e.stale = true;
        }
    }

    /// The listener `l` closed: the name it was published under goes stale. Found by the listener, not by a walk.
    pub fn mark_stale_listener(&mut self, l: L) {
        self.visit(1);
        let Some(name) = self.by_listener.get(&l) else {
            return;
        };
        self.visit(1);
        if let Some(e) = self.entries.get_mut(name) {
            e.stale = true;
        }
    }

    /// The listener to forward a connection to, for a connection with `view`.
    pub fn lookup(&self, view: &View, name: &[u8]) -> Result<&L, Lookup> {
        if !view.allows(name) {
            return Err(Lookup::NotFound);
        }
        match self.entries.get(name) {
            None => Err(Lookup::NotFound),
            Some(e) if e.stale => Err(Lookup::Unavailable),
            Some(e) => Ok(&e.listener),
        }
    }

    /// One page of the names a connection with `view` can see (stale ones included: they exist): at most `n` names after `after` (all of them
    /// from the start when `after` is empty), in order. Reads the page and no more: the full view is a range of the entries, and a restricted
    /// view a range of its own set.
    pub fn list_after(&self, view: &View, after: &[u8], n: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.visit_after(view, after, n, &mut |k| {
            out.push(k.to_vec());
            true
        });
        out
    }

    /// [`Directory::list_after`] without a vector: `f` is called for each name (the same ones, in the same order) until it answers `false`; a server
    /// builds its reply from them one at a time, so a heap that cannot hold it is a refusal and not an abort.
    pub fn visit_after(
        &self,
        view: &View,
        after: &[u8],
        n: usize,
        f: &mut dyn FnMut(&[u8]) -> bool,
    ) {
        let from = if after.is_empty() {
            Unbounded
        } else {
            Excluded(after)
        };
        let mut given = 0usize;
        match &view.names {
            None => {
                for (k, _) in self.entries.range::<[u8], _>((from, Unbounded)).take(n) {
                    self.visit(1);
                    if !f(k) {
                        return;
                    }
                }
            }
            Some(set) => {
                for k in set.range::<[u8], _>((from, Unbounded)) {
                    if given >= n {
                        break;
                    }
                    self.visit(1);
                    if self.entries.contains_key(k) {
                        given += 1;
                        if !f(k) {
                            return;
                        }
                    }
                }
            }
        }
    }
}
