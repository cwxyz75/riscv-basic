//! The service directory's pure logic (slice SD, SD-SPEC.md): names, the listeners behind them, stale
//! entries, and **views**. A view is a capability-style attenuation: the set of names a connection to the
//! directory may see. Hidden names are indistinguishable from names that do not exist, a view can only be
//! narrowed, and handing a program a view is the grant.
//!
//! Generic over the listener `L` (the runtime stores a channel handle; the model tests store a number).

use crate::{AccountId, Accounts, Refuse, Room};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Unbounded};
use core::sync::atomic::{AtomicU64, Ordering};

/// The longest service name: a file name's (`names::MAX_NAME`, Linux's 255), so that `vol-<name>` and every name the file servers
/// accept can be published. There is no limit on how many names a directory keeps: each is charged to whoever published it (below).
pub const MAX_NAME: usize = names::MAX_NAME;

/// What an entry costs besides its name, as held bytes: its share of the two maps (by name and by listener) and its listener
/// field. The name itself is kept twice (the key of each map), so a published name is charged `2 * name.len() + NAME_ENTRY_BYTES`.
pub const NAME_ENTRY_BYTES: usize = 64;

/// The most opens one pass forwards from one name's queue (`Directory::forward_pass`).
pub const FORWARD_BATCH: usize = 64;

/// What the service did with an open offered to it (`Directory::forward_pass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Delivered,
    Refused,
    Full,
    Closed,
}

/// How a forwarding pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// The queue is empty.
    Done,
    /// The batch ended with opens left: the queue is back in the ready list.
    More,
    /// The listener was full: its queue is blocked until it is writable.
    Blocked,
    /// The listener is gone (or replaced): the opens stay for the republish.
    Stale,
}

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

/// What a waiting open costs besides twice its name, as held bytes: its record in a name's queue, its node of the index by endpoint, and
/// the queue's own slot. The name is kept by the queue (once) and by the index by endpoint (once), and any one of the opens may be the only one
/// that keeps the name, so each is charged `2 * name.len() + PENDING_BYTES`.
pub const PENDING_BYTES: usize = 128;

/// What an open held in a name's queue is charged to its opener, in held bytes.
pub fn pending_bytes(name: &[u8]) -> u32 {
    u32::try_from(2 * name.len() + PENDING_BYTES).unwrap_or(u32::MAX)
}

/// Why a lookup did not produce a listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// No such name (or not in the view: the same answer).
    NotFound,
    /// The name is published but its service is gone (its listener closed), and the open did not ask to wait: an open that waits is held
    /// (`Directory::route`).
    Unavailable,
}

/// What the registry does with an open of `name` (SD-SPEC amendment 2026-12-17, OD420).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route<L> {
    /// Send it to this listener now.
    Forward(L),
    /// Keep the client's endpoint in the name's queue (`Directory::enqueue`): the name is not published, or its service is gone and the open
    /// asked to wait, or opens of the name are already queued and this one goes behind them.
    Queue,
    /// No such name, or not in the view (the same answer), or an open that did not ask to wait on a name nobody has published.
    NotFound,
    /// The service is gone and the open did not ask to wait.
    Unavailable,
}

/// An open held in a name's queue: the client's endpoint, and what the service is to be told about it when it is forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending<L> {
    pub endpoint: L,
    pub flags: u16,
    pub rights: u32,
    /// The account charged `pending_bytes` for it.
    pub payer: AccountId,
}

/// The opens held for one name, oldest first (by a sequence number, so that one can leave from the middle in O(log n)).
struct Queue<L> {
    pending: BTreeMap<u64, Pending<L>>,
    /// The listener the queue is in the ready list under, if it is there.
    ready_as: Option<L>,
    /// The listener refused a forward for lack of room and is watched for WRITABLE: nothing is ready until it is.
    blocked: bool,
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
    /// The opens held for a name, which may have no entry (nobody has published it yet: it is not listed, and a plain open does not find it).
    queues: BTreeMap<Vec<u8>, Queue<L>>,
    /// The name and sequence number of each held open, by the client's endpoint: a client that closes its end is found here, not by a walk.
    by_pending: BTreeMap<L, (Vec<u8>, u64)>,
    next_seq: u64,
    /// The listeners whose queues have opens to forward, in the order they are served (a pass forwards a bounded number from the first).
    ready: VecDeque<L>,
    /// Slots of `ready` that name a listener no longer in use (replaced by a republish, or its queue gone): skipped when they come up.
    garbage: usize,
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
            queues: BTreeMap::new(),
            by_pending: BTreeMap::new(),
            next_seq: 0,
            ready: VecDeque::new(),
            garbage: 0,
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
                    || (self.queues.contains_key(name) && !self.reserve_ready(1))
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
                self.listener_is_up(name, listener);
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
                    || (self.queues.contains_key(name) && !self.reserve_ready(1))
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
                self.listener_is_up(name, listener);
                Ok(None)
            }
        }
    }

    /// Remove a name, crediting its payer and returning its listener to close.
    pub fn unpublish(&mut self, name: &[u8], accounts: &mut Accounts) -> Option<Gone<L>> {
        let e = self.entries.remove(name)?;
        self.by_listener.remove(&e.listener);
        if let Some(q) = self.queues.get_mut(name) {
            // (its listener is gone: the queue is not ready, and the slot it held in the ready list is skipped. The caller closes the opens with
            // `pop_named`)
            q.blocked = false;
            if q.ready_as.take().is_some() {
                self.garbage += 1;
            }
        }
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
        if let Some(q) = self.queues.get_mut(name) {
            q.blocked = false;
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
        if let Some(q) = self.queues.get_mut(name) {
            q.blocked = false;
        }
    }

    /// What to do with an open of `name` by a connection with `view`, `wait` being its wait option (`proto::file::registry::OPEN_WAIT`). A name the
    /// view hides is `NotFound` whatever the option (waiting reveals nothing). While a name has opens queued, an open of it that could be forwarded
    /// goes to the end of the queue instead, so that opens reach the service in the order they came.
    pub fn route(&self, view: &View, name: &[u8], wait: bool) -> Route<L> {
        if !view.allows(name) {
            return Route::NotFound;
        }
        match self.entries.get(name) {
            None if wait => Route::Queue,
            None => Route::NotFound,
            Some(e) if e.stale && wait => Route::Queue,
            Some(e) if e.stale => Route::Unavailable,
            Some(_) if self.queues.contains_key(name) => Route::Queue,
            Some(e) => Route::Forward(e.listener),
        }
    }

    /// Is `name` published, with a live listener?
    pub fn is_live(&self, name: &[u8]) -> bool {
        self.entries.get(name).is_some_and(|e| !e.stale)
    }

    /// Keep an open of `name` (client endpoint `endpoint`, with the `flags` and `rights` the service is to be told) for later, charged
    /// `pending_bytes(name)` to `payer`. The heap's room and the payer's quota are asked first: a refusal (`Quota`, `NoMemory`) changes nothing. The
    /// name needs no entry. A queue of a name that is published now and whose listener is not blocked is ready at once.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &mut self,
        name: &[u8],
        endpoint: L,
        flags: u16,
        rights: u32,
        payer: AccountId,
        accounts: &mut Accounts,
        room: &mut impl Room,
    ) -> Result<(), Refuse> {
        if !valid_name(name) || self.by_pending.contains_key(&endpoint) {
            return Err(Refuse::Invalid);
        }
        let bytes = pending_bytes(name);
        accounts.can_charge_held(payer, bytes)?;
        let new_queue = !self.queues.contains_key(name);
        if !room.room(bytes as usize)
            || !crate::tree_ask(
                &mut *room,
                core::mem::size_of::<u64>() + core::mem::size_of::<Pending<L>>(),
                self.queues.get(name).map_or(0, |q| q.pending.len()),
            )
            || !crate::tree_ask(
                &mut *room,
                core::mem::size_of::<L>() + core::mem::size_of::<(Vec<u8>, u64)>(),
                self.by_pending.len(),
            )
            || (new_queue
                && (!crate::tree_ask(
                    &mut *room,
                    core::mem::size_of::<Vec<u8>>() + core::mem::size_of::<Queue<L>>(),
                    self.queues.len(),
                ) || !self.reserve_ready(1)))
        {
            return Err(Refuse::NoMemory);
        }
        accounts.charge_held(payer, bytes)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        let q = self.queues.entry(name.to_vec()).or_insert(Queue {
            pending: BTreeMap::new(),
            ready_as: None,
            blocked: false,
        });
        q.pending.insert(
            seq,
            Pending {
                endpoint,
                flags,
                rights,
                payer,
            },
        );
        self.by_pending.insert(endpoint, (name.to_vec(), seq));
        Ok(())
    }

    /// Make room in `ready` for one more slot than can be in use now (every queue, and every slot that is garbage): a push is then never an
    /// allocation, wherever it happens. False if the heap cannot grow by it.
    fn reserve_ready(&mut self, extra: usize) -> bool {
        let want = self.queues.len() + self.garbage + extra;
        self.ready
            .try_reserve(want.saturating_sub(self.ready.len()))
            .is_ok()
    }

    /// `listener` is now the live listener of `name`: its queue, if it has one, is ready under it (and not blocked).
    fn listener_is_up(&mut self, name: &[u8], listener: L) {
        Self::make_ready(
            &mut self.queues,
            &mut self.ready,
            &mut self.garbage,
            name,
            listener,
            true,
        );
    }

    /// The body of [`Directory::listener_is_up`] over the fields it changes, so that a caller that holds a borrow of another field (the name, in
    /// `by_listener`) need not copy the name (an allocation that cannot be asked for first). `unblock` clears the queue's blocked flag too.
    fn make_ready(
        queues: &mut BTreeMap<Vec<u8>, Queue<L>>,
        ready: &mut VecDeque<L>,
        garbage: &mut usize,
        name: &[u8],
        listener: L,
        unblock: bool,
    ) {
        let Some(q) = queues.get_mut(name) else {
            return;
        };
        if unblock {
            q.blocked = false;
        }
        if q.blocked {
            return;
        }
        if q.ready_as != Some(listener) {
            if q.ready_as.is_some() {
                *garbage += 1;
            }
            q.ready_as = Some(listener);
            ready.push_back(listener);
        }
    }

    /// The listener of the next queue with opens to forward, taken off the ready list. `None` if there is none. A queue that has more after
    /// a pass is put back at the end with [`Directory::requeue`], so that one name does not starve the others.
    pub fn next_ready(&mut self) -> Option<L> {
        while let Some(l) = self.ready.pop_front() {
            self.visit(1);
            let valid = self
                .by_listener
                .get(&l)
                .and_then(|n| self.queues.get_mut(n))
                .filter(|q| q.ready_as == Some(l));
            let Some(q) = valid else {
                self.garbage = self.garbage.saturating_sub(1);
                continue;
            };
            q.ready_as = None;
            // (a listener that went stale since is not served: its queue waits for the republish)
            let live = self
                .by_listener
                .get(&l)
                .and_then(|n| self.entries.get(n))
                .is_some_and(|e| !e.stale);
            if live {
                return Some(l);
            }
        }
        None
    }

    /// Is any queue ready? (The registry's loop does not sleep while one is.)
    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    /// One pass over the queue `listener` serves: at most [`FORWARD_BATCH`] opens, oldest first, each offered to `send`, so that one name cannot
    /// starve the rest. What `send` answers decides what happens to the open:
    /// - `Delivered`: the service has it (the endpoint is the service's now); the open leaves the queue and its charge is given back;
    /// - `Refused`: the service's queue is out of quota or memory, which no wait will mend: the open leaves the queue and its charge is
    ///   given back, and the caller closes the endpoint (its client sees the end of the channel);
    /// - `Full`: the service's queue has no room for it yet (SHOULD_WAIT): the open stays first, the queue is blocked and the pass ends; the
    ///   caller watches the listener for WRITABLE and calls [`Directory::unblock`] then;
    /// - `Closed`: the service is gone: its name goes stale, the pass ends, and every open stays queued for the republish.
    ///
    /// `left` is called with each open that left the queue (and whether it was delivered), after its charge was given back; the payer's account
    /// is ended after it if that open was all that kept it. A queue with opens left (the batch ended) is put back at the end of the ready list.
    pub fn forward_pass(
        &mut self,
        listener: L,
        accounts: &mut Accounts,
        send: &mut dyn FnMut(&Pending<L>) -> Sent,
        left: &mut dyn FnMut(Pending<L>, bool),
    ) -> Pass {
        // (the name is taken out of the index by listener for the pass, and put back: no copy)
        let Some(name) = self.by_listener.get_mut(&listener).map(core::mem::take) else {
            return Pass::Stale;
        };
        let end = self.pass(&name, listener, accounts, send, left);
        if let Some(slot) = self.by_listener.get_mut(&listener) {
            *slot = name;
        }
        end
    }

    fn pass(
        &mut self,
        name: &[u8],
        listener: L,
        accounts: &mut Accounts,
        send: &mut dyn FnMut(&Pending<L>) -> Sent,
        left: &mut dyn FnMut(Pending<L>, bool),
    ) -> Pass {
        for _ in 0..FORWARD_BATCH {
            let Some((seq, p)) = self
                .queues
                .get(name)
                .and_then(|q| q.pending.first_key_value().map(|(k, v)| (*k, *v)))
            else {
                return Pass::Done;
            };
            match send(&p) {
                s @ (Sent::Delivered | Sent::Refused) => {
                    let p = self
                        .take(name, seq, accounts)
                        .expect("the open was just seen");
                    let payer = p.payer;
                    left(p, s == Sent::Delivered);
                    accounts.reap(payer);
                }
                Sent::Full => {
                    if let Some(q) = self.queues.get_mut(name) {
                        q.blocked = true;
                    }
                    return Pass::Blocked;
                }
                Sent::Closed => {
                    self.mark_stale(name);
                    return Pass::Stale;
                }
            }
        }
        if self.queues.contains_key(name) {
            Self::make_ready(
                &mut self.queues,
                &mut self.ready,
                &mut self.garbage,
                name,
                listener,
                false,
            );
            Pass::More
        } else {
            Pass::Done
        }
    }

    /// Take the oldest open held for the name `listener` serves (see [`Directory::pop_named`]).
    pub fn pop(&mut self, listener: L, accounts: &mut Accounts) -> Option<Pending<L>> {
        let name = self.by_listener.get_mut(&listener).map(core::mem::take)?;
        let p = self.pop_named(&name, accounts);
        if let Some(slot) = self.by_listener.get_mut(&listener) {
            *slot = name;
        }
        p
    }

    /// Take the oldest open held for `name`, and give back its charge: the way an unpublished name's opens are closed one by one (the caller closes
    /// each endpoint and ends the payer's account if that was all that kept it).
    pub fn pop_named(&mut self, name: &[u8], accounts: &mut Accounts) -> Option<Pending<L>> {
        let q = self.queues.get_mut(name)?;
        let (seq, _) = q.pending.first_key_value().map(|(k, v)| (*k, *v))?;
        self.take(name, seq, accounts)
    }

    fn take(&mut self, name: &[u8], seq: u64, accounts: &mut Accounts) -> Option<Pending<L>> {
        let q = self.queues.get_mut(name)?;
        let p = q.pending.remove(&seq)?;
        self.by_pending.remove(&p.endpoint);
        accounts.release_held(p.payer, pending_bytes(name));
        if q.pending.is_empty() {
            let q = self.queues.remove(name).expect("the queue was just seen");
            if q.ready_as.is_some() {
                self.garbage += 1;
            }
        }
        Some(p)
    }

    /// The client of the open held on `endpoint` closed its end: drop that open and give back its charge. Found by the endpoint, not by a walk.
    pub fn cancel(&mut self, endpoint: L, accounts: &mut Accounts) -> Option<Pending<L>> {
        self.visit(1);
        let (name, seq) = self.by_pending.remove(&endpoint)?;
        self.take(&name, seq, accounts)
    }

    /// The forward to `listener` was refused for room (SHOULD_WAIT): nothing of its queue is ready until [`Directory::unblock`]. False if it
    /// was blocked already or serves no queue (the caller watches the listener for WRITABLE only on true).
    pub fn block(&mut self, listener: L) -> bool {
        let Some(name) = self.by_listener.get(&listener) else {
            return false;
        };
        match self.queues.get_mut(name) {
            Some(q) if !q.blocked => {
                q.blocked = true;
                true
            }
            _ => false,
        }
    }

    /// Is the queue `listener` serves waiting for the listener to be writable?
    pub fn is_blocked(&self, listener: L) -> bool {
        self.by_listener
            .get(&listener)
            .and_then(|n| self.queues.get(n))
            .is_some_and(|q| q.blocked)
    }

    /// The listener is writable again: its queue is ready.
    pub fn unblock(&mut self, listener: L) {
        let Some(name) = self.by_listener.get(&listener) else {
            return;
        };
        if self.entries.get(name).is_some_and(|e| !e.stale) {
            Self::make_ready(
                &mut self.queues,
                &mut self.ready,
                &mut self.garbage,
                name,
                listener,
                true,
            );
        } else if let Some(q) = self.queues.get_mut(name) {
            q.blocked = false;
        }
    }

    /// A pass left opens in the queue `listener` serves: it goes to the end of the ready list.
    pub fn requeue(&mut self, listener: L) {
        let Some(name) = self.by_listener.get(&listener) else {
            return;
        };
        Self::make_ready(
            &mut self.queues,
            &mut self.ready,
            &mut self.garbage,
            name,
            listener,
            false,
        );
    }

    /// How many opens are held for `name`.
    pub fn pending_len(&self, name: &[u8]) -> usize {
        self.queues.get(name).map_or(0, |q| q.pending.len())
    }

    /// How many opens are held in all.
    pub fn pending_total(&self) -> usize {
        self.by_pending.len()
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
