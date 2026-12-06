//! Observers on each object, and the signal words stored with them (W-SPEC amendment of 2026-12-04, items 1, 2 and 5; OD277; WOB1).
//!
//! **What this is.** Each registry object holds a *stored* signal word and a list of **observers**: a thread waiting for a mask of signals (`Mask`; or
//! `Poller`, the `port_wait` kind that takes the baton), a `channel_call` waiting for the reply with a transaction id or its peer going (`Call`, found
//! through a map from `(channel end, transaction id)` so a reply wakes its caller without a look at the queue or at the other callers), and a port
//! binding (the registry's reverse index `bound_by`, one entry per binding, which is the object's list of bindings). A mutation stores the new word
//! (`Registry::settle`) and notifies, in the same section: thread observers whose mask the word now meets are removed and their ids collected; each
//! binding tells its port, which lists it (PQ1: first come, first listed) and is itself settled. The wakes are **returned as a value**
//! (`Registry::take_notify`): the thread ids to wake and the ports whose ready lists changed, to be acted on after the section's locks are let go.
//!
//! **Room is prepaid (KT9).** A thread is *admitted* once (`obs_admit`, an R point): that makes its wait record and the room in the answer for every
//! thread admitted. Registering, forgetting, notifying and removing allocate nothing, except that a `Call` registration reserves its map entry, so it can
//! be refused (`NoMem`) before anything changes. A binding's room is its charge (`port_bind`).
//!
//! **Handle removal** (`Registry::handle_gone`) returns only the observers registered *through that handle*; a destroyed object returns all of its.
//!
//! **On in the kernel** (WOB2: `prealloc` turns it on). The registry observes only after `Registry::obs_enable` (the host tests' registries call it themselves): every hook
//! below is then one test of a flag. The dirty log and the wait table are gone: this is the kernel's only wake path.
//! (The lists are the registry's here, under its one lock; the epic's split gives each object its own lock and its own copy of this state.)

use crate::chunkvec::ChunkVec;
use crate::fmap::{FMap, NoMem};
use crate::object::{ObjId, Object, Registry};

/// A thread id as the kernel names it.
pub type Tid = u64;

pub(crate) const NIL: u32 = u32::MAX;

/// How many answers may be outstanding (taken and not yet given back) at once: a section per hart, and the wakes of the last one.
const SPARES: usize = 8; // (at least; one more than the harts the machine was sized for, when that is more)

/// What an observer waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObsKind {
    /// Any of these signals on the object.
    Mask(u32),
    /// A `port_wait`: a thread that will poll the port when it wakes, so a port wakes one such waiter at a time and relies on the poll to pass the
    /// wake on (L21b; PW). Today's wake-one baton: the order and the limit are `ipc-fast`'s.
    Poller(u32),
    /// The reply with this transaction id on a channel end (a `channel_call`), or the peer going.
    Call(u32),
}

/// The handle an observer waits through: the identity of the table and the handle's value (`HandleTable::id`, `Handle.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Via {
    pub table: u64,
    pub handle: u64,
}

impl Via {
    /// A wait made with no handle (a kernel thread's): no handle removal reaches it.
    pub const NONE: Via = Via {
        table: 0,
        handle: 0,
    };
}

#[derive(Clone, Copy)]
struct On {
    obj: ObjId,
    kind: ObsKind,
    via: Via,
}

/// One admitted thread's wait record: where it waits, if it does, and its place in its object's list (arrival order).
#[derive(Clone, Copy)]
struct Rec {
    thread: Tid,
    on: Option<On>,
    next: u32,
    prev: u32,
    /// The next waiter for the same call (same end, same transaction id): the chain of a map entry.
    cnext: u32,
}

/// A call's entry in its end's map.
#[derive(Clone, Copy)]
struct CallEnt {
    /// The waiters, chained through `Rec::cnext` (`NIL`: none; after the reply woke them the entry stays, with the serial, until the reply is read).
    head: u32,
    /// The serial of the reply, once it was queued.
    serial: Option<u64>,
    /// How many replies with this number were queued since the entry was made and not yet read (a read of one not counted here may undercount: the
    /// entry then goes early and a read by number scans, as it does for a number no call waited for).
    queued: u32,
}

/// What a mutation (or a section of them) asks the caller to do once the locks are let go: the threads to wake, by id, and the ports whose ready list
/// changed (their waiters are to be considered, W-SPEC item 4). Handed out by `Registry::take_notify` and given back by `recycle_notify`, so that the
/// next section allocates nothing.
#[derive(Default)]
pub struct Notify {
    pub threads: ChunkVec<Tid>,
    pub ports: ChunkVec<ObjId>,
}

impl Notify {
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty() && self.ports.is_empty()
    }
}

/// The observer state of a registry (its object lists are threaded through the registry's slots).
#[derive(Default)]
pub struct Observers {
    pub(crate) enabled: bool,
    recs: ChunkVec<Rec>,
    free: ChunkVec<u32>,
    idx: FMap<Tid, u32>,
    /// The calls of each channel end, by transaction id: the waiting record and, once the reply was queued, its serial (so a read by transaction id
    /// finds it). Reserved when the call registers.
    calls: FMap<(ObjId, u32), CallEnt>,
    registered: usize,
    out: Notify,
    /// Emptied answers, sized for every admitted thread and live port, which `take_notify` hands out in turn (so that a section that starts while
    /// another's answer is still being acted on has room). At most `SPARES` answers are outstanding.
    spares: ChunkVec<Notify>,
    /// The ports that have given their baton in this section (a port wakes one poller per section).
    baton: ChunkVec<ObjId>,
    /// Live ports (the room of `out.ports`).
    ports: usize,
    /// A wake that found no room in the answer (a defect: the audit reads it).
    lost: u32,
}

impl<T: Object> Registry<T> {
    /// Turn observing on: the stored words of the live objects are brought up to date (without a notification), and from here every mutation settles.
    /// Fails without memory for the room of the live ports and the answers. (The kernel's registry observes from `prealloc`; a test's calls this.)
    pub fn obs_enable(&mut self) -> Result<(), NoMem> {
        if self.obs.enabled {
            return Ok(());
        }
        let mut ports = 0usize;
        for i in 0..self.slots.len() {
            if self
                .slots
                .get(i)
                .is_some_and(|s| s.obj.as_ref().is_some_and(|o| o.is_port()))
            {
                ports = ports.saturating_add(1);
            }
        }
        self.obs.ports = ports;
        let spares = SPARES.max(crate::harts::boot_harts().saturating_add(1));
        self.obs.spares.try_reserve(spares)?;
        let (t, p) = (self.obs.idx.len(), ports);
        fit(&mut self.obs.out, t, p)?;
        while self.obs.spares.len() < spares {
            let mut n = Notify::default();
            fit(&mut n, t, p)?;
            self.obs.spares.push(n);
        }
        self.obs.enabled = true;
        for i in 0..self.slots.len() {
            let Some(id) = self.live_at(i) else { continue };
            let word = self.derived_word(id).unwrap_or(0);
            if let Some(s) = self.slots.get_mut(i) {
                s.sig = word;
            }
        }
        Ok(())
    }

    /// Is the registry observing?
    pub fn observing(&self) -> bool {
        self.obs.enabled
    }

    /// The word `id`'s object shows now, worked out from its own state and its peer's (`Object::signal_word`): what the stored word is kept equal to.
    pub fn derived_word(&self, id: ObjId) -> Option<u32> {
        let o = self.get(id)?;
        let peer = o.peer().and_then(|p| self.get(p));
        Some(o.signal_word(peer, &self.timers))
    }

    /// The stored signal word of `id` (None if it is gone). Meaningful once the registry observes.
    pub fn stored_signals(&self, id: ObjId) -> Option<u32> {
        self.slot_ref(id).map(|s| s.sig)
    }

    /// Make a thread known (an R point: no memory is `NoMem`, and nothing has changed). Idempotent. It makes the thread's wait record and the room in
    /// the answers for every thread admitted, so that nothing after it allocates (but a `Call`'s map entry).
    pub fn obs_admit(&mut self, thread: Tid) -> Result<(), NoMem> {
        let o = &mut self.obs;
        if o.idx.contains_key(&thread) {
            return Ok(());
        }
        let admitted = o.idx.len().saturating_add(1);
        o.idx.reserve(1)?;
        let need = o.recs.len().saturating_add(1);
        o.recs.try_reserve(1)?;
        o.free.try_reserve(need.saturating_sub(o.free.len()))?;
        o.grow_answers(admitted)?;
        o.baton
            .try_reserve(admitted.saturating_sub(o.baton.len()))?;
        let fresh = Rec {
            thread,
            on: None,
            next: NIL,
            prev: NIL,
            cnext: NIL,
        };
        let slot = match o.free.pop() {
            Some(s) => {
                if let Some(r) = o.recs.get_mut(s as usize) {
                    *r = fresh;
                }
                s
            }
            None => {
                o.recs.push(fresh);
                u32::try_from(o.recs.len().saturating_sub(1)).unwrap_or(NIL)
            }
        };
        o.idx.insert_reserved(thread, slot);
        Ok(())
    }

    /// The thread ended: its record goes, and any registration it still had.
    pub fn obs_retire(&mut self, thread: Tid) {
        self.obs_forget(thread);
        if let Some(slot) = self.obs.idx.remove(&thread) {
            if let Some(r) = self.obs.recs.get_mut(slot as usize) {
                r.thread = u64::MAX;
            }
            if self.obs.free.len() < self.obs.free.capacity() {
                self.obs.free.push(slot);
            }
        }
    }

    /// `thread` (admitted) waits for `kind` on `obj`, through `via`, replacing any earlier registration of its own. The caller has evaluated the
    /// predicate in the same section (PK1). `Ok(false)`: the object is gone (the caller returns BAD_HANDLE). `Err`: no room for a `Call`'s map entry, or
    /// the registry does not observe (the caller does not call it then), and nothing changed.
    pub fn obs_register(
        &mut self,
        thread: Tid,
        obj: ObjId,
        kind: ObsKind,
        via: Via,
    ) -> Result<bool, NoMem> {
        if !self.obs.enabled {
            return Err(NoMem);
        }
        let Some(&rec) = self.obs.idx.get(&thread) else {
            debug_assert!(false, "a thread registers only after it is admitted");
            return Err(NoMem);
        };
        if self.slot_ref(obj).is_none() {
            return Ok(false);
        }
        if let ObsKind::Call(_) = kind {
            self.obs.calls.reserve(1)?;
        }
        self.obs_forget(thread);
        if let Some(r) = self.obs.recs.get_mut(rec as usize) {
            r.on = Some(On { obj, kind, via });
        }
        self.list_append(obj.index(), rec);
        if let ObsKind::Call(txid) = kind {
            // (callers waiting for one number on one end are woken together: the entry chains them)
            let head = match self.obs.calls.get_mut(&(obj, txid)) {
                Some(e) => core::mem::replace(&mut e.head, rec),
                None => {
                    self.obs.calls.insert_reserved(
                        (obj, txid),
                        CallEnt {
                            head: rec,
                            serial: None,
                            queued: 0,
                        },
                    );
                    NIL
                }
            };
            if let Some(r) = self.obs.recs.get_mut(rec as usize) {
                r.cnext = head;
            }
        }
        self.obs.registered = self.obs.registered.saturating_add(1);
        Ok(true)
    }

    /// `thread` was woken another way (a timeout, a kill, or it finished): its registration goes. Whether it had one.
    pub fn obs_forget(&mut self, thread: Tid) -> bool {
        let Some(&rec) = self.obs.idx.get(&thread) else {
            return false;
        };
        self.unregister(rec).is_some()
    }

    /// Where `thread` waits, if it does: the object, what for and through which handle.
    pub fn obs_registration(&self, thread: Tid) -> Option<(ObjId, ObsKind, Via)> {
        let rec = *self.obs.idx.get(&thread)?;
        self.obs
            .recs
            .get(rec as usize)
            .and_then(|r| r.on)
            .map(|on| (on.obj, on.kind, on.via))
    }

    /// How many threads are registered.
    pub fn obs_len(&self) -> usize {
        self.obs.registered
    }

    /// Does a `Call` wait for transaction `txid` on `end`?
    pub fn obs_call_waits(&self, end: ObjId, txid: u32) -> bool {
        self.obs
            .calls
            .get(&(end, txid))
            .is_some_and(|e| e.head != NIL)
    }

    /// Room for one more port's notice (an R point of `port_create`): the answer can then name every live port. A no-op when not observing.
    pub fn obs_port_made(&mut self) -> Result<(), NoMem> {
        if !self.obs.enabled {
            return Ok(());
        }
        let (t, want) = (self.obs.idx.len(), self.obs.ports.saturating_add(1));
        fit(&mut self.obs.out, t, want)?;
        for n in self.obs.spares.iter_mut() {
            fit(n, t, want)?;
        }
        self.obs.ports = want;
        Ok(())
    }

    /// The answer so far (the threads to wake, the ports that changed), emptied here: what comes next collects in an emptied answer of its own (a spare),
    /// so a section that starts before this one's wakes are made loses none. Give it back with `recycle_notify` once acted on. At most `SPARES` answers
    /// may be outstanding.
    pub fn take_notify(&mut self) -> Notify {
        self.obs.baton.clear();
        let next = match self.obs.spares.pop() {
            Some(n) => n,
            None => {
                debug_assert!(
                    false,
                    "more answers outstanding than the registry has spares"
                );
                self.obs.lost = self.obs.lost.saturating_add(1);
                Notify::default()
            }
        };
        core::mem::replace(&mut self.obs.out, next)
    }

    /// The answer, emptied, for a later section's use. (Its room is topped up if a thread or a port was made while it was out, which allocates only
    /// then.)
    pub fn recycle_notify(&mut self, mut n: Notify) {
        n.threads.clear();
        n.ports.clear();
        if self.obs.spares.len() >= self.obs.spares.capacity() {
            return;
        }
        let (t, p) = (self.obs.idx.len(), self.obs.ports);
        // (kept even when its room could not be topped up: a spare short of room is counted as lost wakes by the audit, a spare dropped is every later
        // section's)
        let _ = fit(&mut n, t, p);
        self.obs.spares.push(n);
    }

    /// Is anything waiting to be taken?
    pub fn notify_pending(&self) -> bool {
        !self.obs.out.is_empty()
    }

    /// Wakes that found no room in the answer (zero in a correct kernel).
    pub fn obs_lost(&self) -> u32 {
        self.obs.lost
    }

    // --- the mutation side ---

    /// `id`'s mutation is complete: its stored word, and its peer's (whose word follows it), are brought up to date and their observers notified. A
    /// no-op when not observing.
    pub fn settle(&mut self, id: ObjId) {
        self.settle_asserting(id, 0);
    }

    /// `settle`, for a mutation that **asserts** the signals `bits` of `id`: it writes them to 1, whether or not they were 1 (WOB3, W-SPEC amendment of
    /// 2026-12-04 item 3: a message that arrives at a channel end or a socket, the bits `event_signal` sets, a timer's expiry, an interrupt). The EDGE bindings of
    /// `id` that watch them are listed even when the bits did not rise; a rise alone is an assertion too (an EDGE binding is listed for it as well).
    pub fn settle_asserting(&mut self, id: ObjId, bits: u32) {
        if !self.obs.enabled {
            return;
        }
        let peer = self.get(id).and_then(|o| o.peer());
        match peer {
            Some(p) if p < id => {
                self.settle_one(p, 0);
                self.settle_one(id, bits);
            }
            Some(p) => {
                self.settle_one(id, bits);
                self.settle_one(p, 0);
            }
            None => self.settle_one(id, bits),
        }
    }

    /// `settle` of a port whose ready list changed: it is also named in the answer (once), for its waiters to be considered.
    pub fn settle_port(&mut self, port: ObjId) {
        if !self.obs.enabled {
            return;
        }
        self.port_changed(port);
        self.settle_one(port, 0);
    }

    fn port_changed(&mut self, port: ObjId) {
        if !self.obs.out.ports.contains(&port) {
            if self.obs.out.ports.len() < self.obs.out.ports.capacity() {
                self.obs.out.ports.push(port);
            } else {
                debug_assert!(false, "the answer has room for every live port");
                self.obs.lost = self.obs.lost.saturating_add(1);
            }
        }
    }

    /// Store `id`'s word and notify what it concerns: the thread observers its mask meets, the bindings (each tells its port, which is settled). `asserted`
    /// is what the mutation wrote to 1 without a rise (`settle_asserting`); the bits that rose are asserted as well.
    fn settle_one(&mut self, id: ObjId, asserted: u32) {
        let Some(word) = self.derived_word(id) else {
            return;
        };
        let (watched, index, asserted) = match self.slot_mut_ref(id) {
            Some(s) => {
                let rose = word & !s.sig;
                s.sig = word;
                (s.watchers > 0, id.index(), (asserted & word) | rose)
            }
            None => return,
        };
        self.eval_list(index, id, word);
        if watched {
            self.cascade(id, Some(word), asserted);
        }
    }

    /// The bindings of `obj` are told its signals (`None`: it is gone), each port's list is brought up to date, and each port that lost or gained an
    /// entry is named in the answer and settled (once, after all its bindings of `obj`).
    fn cascade(&mut self, obj: ObjId, signals: Option<u32>, asserted: u32) {
        let mut after = None;
        let mut last: Option<ObjId> = None;
        let mut changed = false;
        while let Some((port, slot)) = self.bound_next(obj, after) {
            after = Some((port, slot));
            self.port_units_add(1);
            if last != Some(port) {
                if let Some(lp) = last {
                    self.finish_port(lp, changed);
                }
                last = Some(port);
                changed = false;
            }
            if let Some(s) = self.slots.get_mut(port.index() as usize) {
                if s.gen == port.gen() {
                    if let Some(o) = s.obj.as_mut() {
                        changed |= o.binding_signals(slot, signals, asserted);
                    }
                }
            }
        }
        if let Some(lp) = last {
            self.finish_port(lp, changed);
        }
    }

    fn finish_port(&mut self, port: ObjId, changed: bool) {
        if changed {
            self.port_changed(port);
        }
        // (the negative control `fault-port-no-binder-wake`: a bound object's change does not settle the ports that bind it, so their waiters are never woken by it)
        if cfg!(feature = "fault-port-no-binder-wake") {
            return;
        }
        self.settle_one(port, 0);
    }

    /// Notify the observers on `id`'s list (its slot `index`) against `word`: a `Mask` observer whose mask is met, a `Poller` whose mask is met (one per
    /// port per section: the baton), a `Call` when the peer has gone. Each is removed and its thread collected.
    fn eval_list(&mut self, index: u32, id: ObjId, word: u32) {
        let mut cur = self.slots.get(index as usize).map_or(NIL, |s| s.ohead);
        while cur != NIL {
            let Some(r) = self.obs.recs.get(cur as usize).copied() else {
                break;
            };
            let slot = cur;
            cur = r.next;
            let Some(on) = r.on else { continue };
            let hit = match on.kind {
                ObsKind::Mask(m) => word & m != 0,
                ObsKind::Poller(m) => {
                    word & m != 0 && {
                        if self.obs.baton.contains(&id) {
                            false
                        } else if self.obs.baton.len() < self.obs.baton.capacity() {
                            self.obs.baton.push(id);
                            true
                        } else {
                            true // (no room to remember it: wake this one, and the polls pass it on)
                        }
                    }
                }
                ObsKind::Call(_) => word & abi::signals::PEER_CLOSED != 0,
            };
            if hit {
                self.unregister(slot);
                self.collect(r.thread);
            }
        }
    }

    /// A message whose first four bytes are `txid` was queued at channel end `end`, with `serial`: the calls waiting for that reply, if any, are woken
    /// (their registrations removed; the entry stays, with the serial, until the reply is read: `obs_call_taken`).
    pub fn obs_call_arrived(&mut self, end: ObjId, txid: u32, serial: u64) {
        if !self.obs.enabled {
            return;
        }
        let Some(ent) = self.obs.calls.get_mut(&(end, txid)) else {
            return;
        };
        ent.queued = ent.queued.saturating_add(1);
        if ent.serial.is_none() {
            ent.serial = Some(serial); // (a second reply with the same number: the first stays the one a read by number finds)
        }
        let mut cur = core::mem::replace(&mut ent.head, NIL);
        while cur != NIL {
            let Some(r) = self.obs.recs.get(cur as usize) else {
                break;
            };
            let (thread, next) = (r.thread, r.cnext);
            let rec = cur;
            cur = next;
            self.unregister_keep(rec);
            if let Some(r) = self.obs.recs.get_mut(rec as usize) {
                r.cnext = NIL;
            }
            self.collect(thread);
        }
    }

    /// The message with `serial` was taken from `end`'s queue (its first four bytes were `txid`): a call's entry for it is complete.
    pub fn obs_call_taken(&mut self, end: ObjId, txid: u32, serial: u64) {
        if !self.obs.enabled {
            return;
        }
        let key = (end, txid);
        let Some(e) = self.obs.calls.get_mut(&key) else {
            return;
        };
        if e.serial == Some(serial) {
            e.serial = None;
        }
        // (a reply other than the one the entry remembers is read: one fewer is queued)
        e.queued = e.queued.saturating_sub(1);
        if e.head == NIL && e.queued == 0 {
            self.obs.calls.remove(&key);
        }
    }

    /// Is a reply with `txid` queued at `end` that a call's entry counted (so a call that registers now must not wait)?
    pub fn obs_call_replied(&self, end: ObjId, txid: u32) -> bool {
        self.obs
            .calls
            .get(&(end, txid))
            .is_some_and(|e| e.queued > 0)
    }

    /// The serial of the reply a call on `end` with `txid` received, if it has and it is still queued.
    pub fn obs_call_serial(&self, end: ObjId, txid: u32) -> Option<u64> {
        self.obs.calls.get(&(end, txid)).and_then(|e| e.serial)
    }

    /// A handle to `obj` was removed (called by `handle_gone`): the observers registered through it are removed and woken (they return BAD_HANDLE); those
    /// registered through other handles to the object are untouched.
    pub(crate) fn obs_through(&mut self, obj: ObjId, table: u64, handle: u64) {
        if !self.obs.enabled {
            return;
        }
        let mut cur = self.slot_ref(obj).map_or(NIL, |s| s.ohead);
        while cur != NIL {
            let Some(r) = self.obs.recs.get(cur as usize).copied() else {
                break;
            };
            let slot = cur;
            cur = r.next;
            if r.on
                .is_some_and(|on| on.via.table == table && on.via.handle == handle)
            {
                self.unregister(slot);
                self.collect(r.thread);
            }
        }
    }

    /// The object in slot `index` was destroyed: every observer of it is removed and woken, and its bindings are told it is gone.
    pub(crate) fn obs_destroyed(&mut self, id: ObjId) {
        if !self.obs.enabled {
            return;
        }
        let mut cur = self.slots.get(id.index() as usize).map_or(NIL, |s| s.ohead);
        while cur != NIL {
            let Some(r) = self.obs.recs.get(cur as usize).copied() else {
                break;
            };
            let slot = cur;
            cur = r.next;
            self.unregister(slot);
            self.collect(r.thread);
        }
        if let Some(s) = self.slots.get_mut(id.index() as usize) {
            s.sig = 0;
        }
        // (a port that is gone has no waiters to consider: it leaves the answer, whose room is for the live ports)
        self.obs.out.ports.retain(|p| *p != id);
        // (the calls of the end: their replies go with it)
        let (lo, hi) = ((id, 0u32), (id, u32::MAX));
        while let Some((&k, _)) = self.obs.calls.range(lo..=hi).next() {
            self.obs.calls.remove(&k);
        }
        self.cascade(id, None, 0);
    }

    /// A port was destroyed (the room of the answer follows the live ports).
    pub(crate) fn obs_port_gone(&mut self) {
        self.obs.ports = self.obs.ports.saturating_sub(1);
    }

    fn collect(&mut self, thread: Tid) {
        if self.obs.out.threads.len() < self.obs.out.threads.capacity() {
            self.obs.out.threads.push(thread);
        } else {
            debug_assert!(false, "the answer has room for every admitted thread");
            self.obs.lost = self.obs.lost.saturating_add(1);
        }
    }

    // --- the lists ---

    /// Append record `rec` at the tail of the list of slot `index`.
    fn list_append(&mut self, index: u32, rec: u32) {
        let tail = self.slots.get(index as usize).map_or(NIL, |s| s.otail);
        if let Some(r) = self.obs.recs.get_mut(rec as usize) {
            r.prev = tail;
            r.next = NIL;
        }
        if tail == NIL {
            if let Some(s) = self.slots.get_mut(index as usize) {
                s.ohead = rec;
            }
        } else if let Some(t) = self.obs.recs.get_mut(tail as usize) {
            t.next = rec;
        }
        if let Some(s) = self.slots.get_mut(index as usize) {
            s.otail = rec;
        }
    }

    /// Take record `rec` out of its object's list and its map; what it waited on.
    fn unregister(&mut self, rec: u32) -> Option<On> {
        let on = self.unregister_keep(rec)?;
        if let ObsKind::Call(txid) = on.kind {
            self.chain_remove((on.obj, txid), rec);
        }
        Some(on)
    }

    /// Take `rec` out of the chain of the call entry `key` (the entry goes when it has no waiter and no reply).
    fn chain_remove(&mut self, key: (ObjId, u32), rec: u32) {
        let next = self.obs.recs.get(rec as usize).map_or(NIL, |r| r.cnext);
        let Some(head) = self.obs.calls.get(&key).map(|e| e.head) else {
            return;
        };
        if head == rec {
            if let Some(e) = self.obs.calls.get_mut(&key) {
                e.head = next;
            }
        } else {
            let mut cur = head;
            while cur != NIL {
                let after = self.obs.recs.get(cur as usize).map_or(NIL, |r| r.cnext);
                if after == rec {
                    if let Some(r) = self.obs.recs.get_mut(cur as usize) {
                        r.cnext = next;
                    }
                    break;
                }
                cur = after;
            }
        }
        if let Some(r) = self.obs.recs.get_mut(rec as usize) {
            r.cnext = NIL;
        }
        if self
            .obs
            .calls
            .get(&key)
            .is_some_and(|e| e.head == NIL && e.queued == 0)
        {
            self.obs.calls.remove(&key);
        }
    }

    /// `unregister`, leaving a call's map entry.
    fn unregister_keep(&mut self, rec: u32) -> Option<On> {
        let (on, prev, next) = {
            let r = self.obs.recs.get(rec as usize)?;
            (r.on?, r.prev, r.next)
        };
        let index = on.obj.index();
        if prev == NIL {
            if let Some(s) = self.slots.get_mut(index as usize) {
                s.ohead = next;
            }
        } else if let Some(p) = self.obs.recs.get_mut(prev as usize) {
            p.next = next;
        }
        if next == NIL {
            if let Some(s) = self.slots.get_mut(index as usize) {
                s.otail = prev;
            }
        } else if let Some(n) = self.obs.recs.get_mut(next as usize) {
            n.prev = prev;
        }
        if let Some(r) = self.obs.recs.get_mut(rec as usize) {
            r.on = None;
            r.next = NIL;
            r.prev = NIL;
        }
        self.obs.registered = self.obs.registered.saturating_sub(1);
        Some(on)
    }

    /// Every thread that waits now: (thread, object, what for, through which handle), for the stall report and the audits.
    pub fn obs_registrations(&self) -> alloc::vec::Vec<(Tid, ObjId, ObsKind, Via)> {
        self.obs
            .recs
            .iter()
            .filter_map(|r| r.on.map(|on| (r.thread, on.obj, on.kind, on.via)))
            .collect()
    }

    /// The `wait-audit` check (W-SPEC amendment of 2026-12-04, item 5; WOB2): after a section, no observer that is still registered has a true predicate. A `Mask`
    /// observer's mask meets no bit of its object's stored word, and a `Call` has neither its peer gone nor its reply queued. (A `Poller` may: the port wakes one
    /// at a time and the poll passes the baton on, L21b.) An observer on a dead object is also a defect: its destruction wakes them all.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the `wait-audit` debug feature and the tests: the report is formatted text)
    pub fn obs_audit_waiting(&self) -> Result<(), alloc::string::String> {
        for r in self.obs.recs.iter() {
            let Some(on) = r.on else { continue };
            let Some(slot) = self.slot_ref(on.obj) else {
                return Err(alloc::format!("thread {} waits on a dead object", r.thread));
            };
            match on.kind {
                ObsKind::Mask(m) if slot.sig & m != 0 => {
                    return Err(alloc::format!(
                        "thread {} waits for {m:#x} on {:?}, whose word is {:#x}, and was not woken",
                        r.thread,
                        on.obj,
                        slot.sig
                    ));
                }
                ObsKind::Call(t)
                    if slot.sig & abi::signals::PEER_CLOSED != 0
                        || self.obs_call_replied(on.obj, t) =>
                {
                    return Err(alloc::format!(
                        "thread {} waits for the reply {t} on {:?}, which came or whose peer went, and was not woken",
                        r.thread,
                        on.obj
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Audit: each live object's stored word is what its state derives (a registry that observes), every list holds exactly the registered records of
    /// its object, in both directions, the `Call` map names exactly the `Call` registrations, and no wake was lost.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn obs_audit(&self) -> Result<(), alloc::string::String> {
        if self.obs.lost != 0 {
            return Err("a wake found no room in the answer".into());
        }
        let mut listed = 0usize;
        for i in 0..self.slots.len() {
            let Some(s) = self.slots.get(i) else { continue };
            if let Some(id) = self.live_at(i) {
                if let Some(w) = self.derived_word(id) {
                    if w != s.sig {
                        return Err(alloc::format!(
                            "{id:?}: the stored word is {:#x}, its state derives {w:#x}",
                            s.sig
                        ));
                    }
                }
            }
            let (mut cur, mut prev) = (s.ohead, NIL);
            while cur != NIL {
                let Some(r) = self.obs.recs.get(cur as usize) else {
                    return Err("a list names a record that does not exist".into());
                };
                let Some(on) = r.on else {
                    return Err(alloc::format!(
                        "thread {} is listed, not registered",
                        r.thread
                    ));
                };
                if on.obj.index() as usize != i {
                    return Err(alloc::format!("thread {} is on the wrong list", r.thread));
                }
                if r.prev != prev {
                    return Err(alloc::format!("thread {} has a broken back link", r.thread));
                }
                if self.obs.idx.get(&r.thread) != Some(&cur) {
                    return Err(alloc::format!(
                        "thread {} is registered inconsistently",
                        r.thread
                    ));
                }
                if self.slot_ref(on.obj).is_none() {
                    return Err(alloc::format!("thread {} waits on a dead object", r.thread));
                }
                listed = listed.saturating_add(1);
                prev = cur;
                cur = r.next;
                if listed > self.obs.recs.len() {
                    return Err("a list loops".into());
                }
            }
            if prev != s.otail {
                return Err(alloc::format!("list {i} has the wrong tail"));
            }
        }
        if listed != self.obs.registered {
            return Err("the lists and the count disagree".into());
        }
        let waiting = self
            .obs
            .recs
            .iter()
            .filter(|r| {
                matches!(
                    r.on,
                    Some(On {
                        kind: ObsKind::Call(_),
                        ..
                    })
                )
            })
            .count();
        let mut chained = 0usize;
        for (&(end, txid), ent) in self.obs.calls.iter() {
            if ent.head == NIL && ent.queued == 0 {
                return Err("an empty call entry".into());
            }
            if self.slot_ref(end).is_none() {
                return Err("a call entry of a dead end".into());
            }
            let mut cur = ent.head;
            while cur != NIL {
                match self.obs.recs.get(cur as usize) {
                    Some(r) => match r.on {
                        Some(On {
                            obj,
                            kind: ObsKind::Call(t),
                            ..
                        }) if obj == end && t == txid => {}
                        _ => {
                            return Err(
                                "the call map names a record that does not wait for it".into()
                            )
                        }
                    },
                    None => return Err("the call map names a record that does not exist".into()),
                }
                chained = chained.saturating_add(1);
                if chained > self.obs.recs.len() {
                    return Err("a call chain loops".into());
                }
                cur = self.obs.recs.get(cur as usize).map_or(NIL, |r| r.cnext);
            }
        }
        if waiting != chained {
            return Err("the call map and the registrations disagree".into());
        }
        Ok(())
    }
}

/// Make `n` roomy enough for `threads` admitted threads and `ports` live ports (it allocates only to grow).
#[inline(never)]
fn fit(n: &mut Notify, threads: usize, ports: usize) -> Result<(), NoMem> {
    n.threads
        .try_reserve(threads.saturating_sub(n.threads.len()))?;
    n.ports.try_reserve(ports.saturating_sub(n.ports.len()))?;
    Ok(())
}

impl Observers {
    /// Room in the answers (the one collecting and the spares) for `threads` admitted threads.
    #[inline(never)]
    fn grow_answers(&mut self, threads: usize) -> Result<(), NoMem> {
        if self.enabled {
            let ports = self.ports;
            fit(&mut self.out, threads, ports)?;
            for n in self.spares.iter_mut() {
                fit(n, threads, ports)?;
            }
        }
        Ok(())
    }
}
