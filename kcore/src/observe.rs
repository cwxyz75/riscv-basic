//! Observers on each object, and the signal words stored with them (W-SPEC amendment of 2026-12-04, items 1, 2 and 5; OD277; WOB1).
//!
//! **What this is.** Each registry object holds a *stored* signal word and a list of **observers**: a thread waiting for a mask of signals (`Mask`; or
//! `Poller`, the `port_wait` kind that takes the baton), a `channel_call` waiting for the reply with a transaction id or its peer going (`Call`, found
//! through a map from `(channel end, transaction id)` so a reply wakes its caller without a look at the queue or at the other callers), and a port
//! binding (the object's own list of its bindings, `Slot::binds`, one entry per binding). A mutation stores the new word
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
use crate::object::{ObjId, Object, Registry, Slot};
use crate::obsrec::{ObsList, On, Rec};

/// A thread id as the kernel names it.
pub type Tid = u64;

pub(crate) const NIL: u32 = crate::obsrec::NIL;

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

/// A call's entry in its end's map.
#[derive(Clone, Copy)]
pub struct CallEnt {
    /// The waiters, chained through `Rec::cnext` (`NIL`: none; after the reply woke them the entry stays, with the serial, until the reply is read).
    head: u32,
    /// The serial of the reply, once it was queued.
    serial: Option<u64>,
    /// How many replies with this number were queued since the entry was made and not yet read (a read of one not counted here may undercount: the
    /// entry then goes early and a read by number scans, as it does for a number no call waited for).
    queued: u32,
}

/// A channel end's calls, by transaction id (OSP4 phase 2: in the end's own body, under its lock, `Object::call_map`; it goes with the end).
pub type CallMap = FMap<u32, CallEnt>;

/// A call map's entry for `txid` is done with (no waiter, no reply counted): it goes.
fn call_tidy(map: &mut CallMap, txid: u32) {
    if map
        .get(&txid)
        .is_some_and(|e| e.head == NIL && e.queued == 0)
    {
        map.remove(&txid);
    }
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
    /// Records of the shared table handed out so far (`Shared::recs`, OSP4 phase 2): every index below it was a thread's.
    used: u32,
    free: ChunkVec<u32>,
    idx: FMap<Tid, u32>,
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
        for i in 0..self.cells.len() {
            if self
                .at(i as u32, |s| s.obj.as_ref().is_some_and(|o| o.is_port()))
                .unwrap_or(false)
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
        for i in 0..self.cells.len() {
            let Some(id) = self.live_at(i) else { continue };
            let word = self.derived_word(id).unwrap_or(0);
            self.store_word(id, word);
        }
        Ok(())
    }

    /// Is the registry observing?
    pub fn observing(&self) -> bool {
        self.obs.enabled
    }

    /// The word `id`'s object shows now, worked out from its own state and its peer's (`Object::signal_word`): what the stored word is kept equal to.
    pub fn derived_word(&self, id: ObjId) -> Option<u32> {
        // (the object and its peer under their locks, the lower first: its word follows its peer's state; a port's, under its second lock)
        let (peer, port) = self.with_obj(id, |o| (o.peer(), o.is_port()))?;
        if port {
            return self.with_q(id, |q| T::q_word(q)).flatten();
        }
        match peer {
            Some(p) if p != id => {
                self.with_pair(id, p, |o, peer| o.map(|o| o.signal_word(peer.map(|p| &*p))))
            }
            _ => self.with_obj(id, |o| o.signal_word(None)),
        }
    }

    /// The stored signal word of `id` (None if it is gone). Meaningful once the registry observes.
    pub fn stored_signals(&self, id: ObjId) -> Option<u32> {
        if self.with_obj(id, |o| o.is_port())? {
            return self
                .with_q(id, |q| T::q_list(q).map(|(_, sig)| *sig))
                .flatten();
        }
        self.with_slot(id, |s| s.sig)
    }

    /// Store `word` as `id`'s stored word (in its slot, or with a port's ready list).
    fn store_word(&mut self, id: ObjId, word: u32) {
        if self.with_obj(id, |o| o.is_port()) == Some(true) {
            self.with_q(id, |q| {
                if let Some((_, sig)) = T::q_list(q) {
                    *sig = word;
                }
            });
        } else {
            self.with_slot(id, |s| s.sig = word);
        }
    }

    /// `f` on the list of observers of `id` (`q`: a port's, under its second lock, while it is `id`'s: a destroyed port's went with its state), its
    /// stored word and its end's call map. The slot's list by index: a destroyed object's list is emptied this way.
    fn with_list(&mut self, id: ObjId, q: bool, f: &mut ListFn<'_>) {
        let Registry {
            cells, obs, shared, ..
        } = self;
        let recs = &shared.recs;
        if q {
            cells.with_q_of(id, &mut |qq| {
                if let Some((ol, sig)) = T::q_list(qq) {
                    f(obs, recs, ol, sig, None);
                }
            });
        } else {
            cells.with(id.index(), &mut |s| {
                let Slot { ol, sig, obj, .. } = s;
                f(obs, recs, ol, sig, obj.as_mut().and_then(|o| o.call_map()));
            });
        }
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
        let need = (o.used as usize).saturating_add(1);
        o.free.try_reserve(need.saturating_sub(o.free.len()))?;
        o.grow_answers(admitted)?;
        o.baton
            .try_reserve(admitted.saturating_sub(o.baton.len()))?;
        // (a record of the shared table: a free one, or the next; the table grows only while the registry owns it alone, the kernel's is sized at boot)
        let slot = match self.obs.free.pop() {
            Some(s) => s,
            None => {
                let next = self.obs.used;
                if next as usize >= self.shared.recs.capacity() {
                    let cap = self.shared.recs.capacity().saturating_mul(2).max(16);
                    self.set_obs_capacity(cap)?;
                }
                self.obs.used = next.saturating_add(1);
                next
            }
        };
        self.shared.recs.set(slot, Rec::fresh(thread));
        self.obs.idx.insert_reserved(thread, slot);
        Ok(())
    }

    /// The thread ended: its record goes, and any registration it still had.
    pub fn obs_retire(&mut self, thread: Tid) {
        self.obs_forget(thread);
        if let Some(slot) = self.obs.idx.remove(&thread) {
            self.shared.recs.set(slot, Rec::fresh(u64::MAX));
            if self.obs.free.len() < self.obs.free.capacity() {
                self.obs.free.push(slot);
            }
        }
    }

    /// `thread` (admitted) waits for `kind` on `obj`, through `via`, replacing any earlier registration of its own. The predicate is evaluated again
    /// against the stored word (and, for a `Call`, the end's map) **under the lock of the list the record goes on**, in the take that appends it (PK1
    /// with no lock around the caller's look and the registration, OSP4 review finding 4: a mutation settles in its own take, so between the caller's
    /// look and this take it either has stored its word, which this sees, or comes after the append, and wakes the record). `Ok(true)`: registered.
    /// `Ok(false)`: not registered, because the predicate already holds or the object is gone; the caller does not sleep but looks again (a gone
    /// object's handle answers BAD_HANDLE). `Err`: no room for a `Call`'s map entry (made in the take that inserts it), or the registry does not
    /// observe (the caller does not call it then): the thread is not registered (an earlier registration of its own is gone).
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
        if !self.is_alive(obj) {
            return Ok(false);
        }
        self.obs_forget(thread);
        // (on the object's list, and a call in its end's map, in one take of its lock; a port's waiters are under its second lock, taken after)
        let Registry {
            cells, obs, shared, ..
        } = self;
        let recs = &shared.recs;
        // (0: gone, 1: registered, 2: a port, 3: the predicate holds already, 4: no room for a call's entry)
        let mut state = 0u8;
        cells.with(obj.index(), &mut |s| {
            if s.gen != obj.gen() || s.obj.is_none() {
                return;
            }
            if s.obj.as_ref().is_some_and(|o| o.is_port()) {
                state = 2;
                return;
            }
            let Slot {
                ol, obj: o, sig, ..
            } = s;
            let mut map = o.as_mut().and_then(|o| o.call_map());
            if met(kind, *sig, map.as_deref()) {
                state = 3;
                return;
            }
            // (a call's room in the end's own map, made in the take that inserts into it: OSP4 review finding 5)
            if let (ObsKind::Call(_), Some(m)) = (kind, map.as_deref_mut()) {
                if m.reserve(1).is_err() {
                    state = 4;
                    return;
                }
            }
            recs.set_on(rec, Some(On { obj, kind, via }));
            recs.set_q(rec, false);
            obs.append_in(recs, ol, rec);
            if let ObsKind::Call(txid) = kind {
                // (callers waiting for one number on one end are woken together: the entry chains them)
                if let Some(map) = map {
                    let head = match map.get_mut(&txid) {
                        Some(e) => core::mem::replace(&mut e.head, rec),
                        None => {
                            map.insert_reserved(
                                txid,
                                CallEnt {
                                    head: rec,
                                    serial: None,
                                    queued: 0,
                                },
                            );
                            NIL
                        }
                    };
                    recs.set_cnext(rec, head);
                }
            }
            state = 1;
        });
        if state == 2 {
            state = 0;
            cells.with_q_of(obj, &mut |q| {
                if let Some((ol, sig)) = T::q_list(q) {
                    if met(kind, *sig, None) {
                        state = 3;
                        return;
                    }
                    recs.set_on(rec, Some(On { obj, kind, via }));
                    recs.set_q(rec, true);
                    obs.append_in(recs, ol, rec);
                    state = 1;
                }
            });
        }
        if state == 4 {
            return Err(NoMem);
        }
        Ok(state == 1)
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
        self.shared
            .recs
            .get(rec)
            .and_then(|r| r.on)
            .map(|on| (on.obj, on.kind, on.via))
    }

    /// How many threads are registered.
    pub fn obs_len(&self) -> usize {
        self.obs.registered
    }

    /// Does a `Call` wait for transaction `txid` on `end`?
    pub fn obs_call_waits(&self, end: ObjId, txid: u32) -> bool {
        self.with_obj(end, |o| {
            o.call_map_ref()
                .and_then(|m| m.get(&txid))
                .is_some_and(|e| e.head != NIL)
        })
        .unwrap_or(false)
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
        let Some((peer, port)) = self.with_obj(id, |o| (o.peer(), o.is_port())) else {
            return;
        };
        if port {
            self.settle_q(id, bits);
            return;
        }
        self.settle_with_peer(id, peer, bits);
    }

    /// `settle_asserting` of `id`, whose peer (if it has one) the caller knows: the two words are worked out, stored and their lists evaluated in **one
    /// take** of the pair's locks (OSP4: one take per logical operation), and the bindings of either are told after it, the lower object's first.
    pub fn settle_with_peer(&mut self, id: ObjId, peer: Option<ObjId>, bits: u32) {
        let _ = self.with_pair_settled(id, peer, |_, _, _| Settled {
            out: (),
            changed: true,
            asserted: bits,
            arrived: None,
        });
    }

    /// `f` on the slots of `id` and its peer `peer` (which the caller knows; `None` for an object with none, or a peer gone), then **in the same take**
    /// of the pair's locks (ascending) the two words are stored and the lists evaluated, and the calls waiting for the reply `f` says it queued on `id`
    /// are woken: a mutation and its settle are one take (OSP4 review finding 4), so a waiter registering between them cannot be lost (its
    /// registration's look under the lock sees the stored word). The bindings of either are told after the take, the lower object's first. `None` when
    /// `id` is not live (and `f` did not run). `f` says whether it changed anything ([`Settled::changed`]): a refusal settles nothing. `f` is given what
    /// of the registry it may read in the take ([`SettleCx`]: the timers, the meter).
    pub(crate) fn with_pair_settled<R>(
        &mut self,
        id: ObjId,
        peer: Option<ObjId>,
        f: impl FnOnce(&SettleCx<'_, T>, &mut Slot<T>, Option<&mut Slot<T>>) -> Settled<R>,
    ) -> Option<R> {
        let peer = peer.filter(|&p| p != id);
        let other = peer.unwrap_or(id);
        let (out, mine, theirs) = self.pair_settled_take(id, peer, f);
        let mut casc = [(id, mine), (other, theirs)];
        if peer.is_some_and(|p| p < id) {
            casc.swap(0, 1);
        }
        for (oid, r) in casc {
            if let Some((true, word, asserted)) = r {
                self.cascade(oid, Some(word), asserted);
            }
        }
        out
    }

    /// `with_pair_settled`'s take: `f`, then the words stored and the lists evaluated; `f`'s answer and `(watched, word, asserted)` of each (a frame of its
    /// own: KT13).
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn pair_settled_take<R>(
        &mut self,
        id: ObjId,
        peer: Option<ObjId>,
        f: impl FnOnce(&SettleCx<'_, T>, &mut Slot<T>, Option<&mut Slot<T>>) -> Settled<R>,
    ) -> (
        Option<R>,
        Option<(bool, u32, u32)>,
        Option<(bool, u32, u32)>,
    ) {
        let Registry {
            cells,
            obs,
            shared,
            timers,
            ..
        } = self;
        let recs = &shared.recs;
        let enabled = obs.enabled;
        let other = peer.unwrap_or(id);
        crate::object::slot_pair(&**cells, id, other, |a, b| {
            let mut b = if peer.is_some() { b } else { None };
            let Some(a) = a else {
                return (None, None, None);
            };
            let st = f(&SettleCx { timers, shared }, a, b.as_deref_mut());
            if !enabled || !st.changed {
                return (Some(st.out), None, None);
            }
            if let Some((txid, serial)) = st.arrived {
                obs.call_arrived_in(recs, a, txid, serial);
            }
            let (wa, wb) = {
                let oa = a.obj.as_ref();
                let ob = b.as_ref().and_then(|s| s.obj.as_ref());
                (oa.map(|o| o.signal_word(ob)), ob.map(|o| o.signal_word(oa)))
            };
            // (the lower object's list first, as two settles in order did)
            let lower_first = peer.is_none_or(|p| id < p);
            let mut one = |s: Option<&mut Slot<T>>, w: Option<u32>, oid: ObjId, bits: u32| {
                let (s, w) = (s?, w?);
                let rose = w & !s.sig;
                s.sig = w;
                let Slot {
                    ol, obj, watchers, ..
                } = s;
                obs.eval_in(
                    recs,
                    ol,
                    obj.as_mut().and_then(|o| o.call_map()),
                    oid,
                    false,
                    w,
                );
                Some((*watchers > 0, w, (bits & w) | rose))
            };
            let (ra, rb);
            if lower_first {
                ra = one(Some(a), wa, id, st.asserted);
                rb = peer.and_then(|p| one(b, wb, p, 0));
            } else {
                rb = peer.and_then(|p| one(b, wb, p, 0));
                ra = one(Some(a), wa, id, st.asserted);
            }
            (Some(st.out), ra, rb)
        })
    }

    /// `settle` of a port whose ready list changed: it is also named in the answer (once), for its waiters to be considered.
    pub fn settle_port(&mut self, port: ObjId) {
        if !self.obs.enabled {
            return;
        }
        self.port_changed(port);
        self.settle_q(port, 0);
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

    /// Run `f` on what port `port`'s second lock keeps, then store its word and notify its waiters **in the same take** (`PORTQ`, OSP4: a port's
    /// mutation and its settle are one lock take). `None` when `port` names no live object (and `f` did not run). The port is named in the answer.
    pub fn with_port_settled<R>(
        &mut self,
        port: ObjId,
        f: impl FnOnce(&mut T::Q) -> R,
    ) -> Option<R> {
        let Registry {
            cells, obs, shared, ..
        } = self;
        if cells.published(port.index()) != Some(port.gen()) {
            return None;
        }
        let enabled = obs.enabled;
        let mut f = Some(f);
        let mut out = None;
        cells.with_q_of(port, &mut |q| {
            let Some(f) = f.take() else { return };
            out = Some(f(q));
            if !enabled {
                return;
            }
            let Some(word) = T::q_word(q) else {
                return;
            };
            if let Some((ol, sig)) = T::q_list(q) {
                *sig = word;
                obs.eval_in(&shared.recs, ol, None, port, true, word);
            }
        });
        if enabled && out.is_some() {
            self.port_changed(port);
        }
        out
    }

    /// Store a port's word and notify its waiters, under its second lock (`PORTQ`: its ready list, its waiters and their stored word). `asserted` is what the
    /// mutation wrote to 1 (a port is bound by nothing, so it tells no binding).
    fn settle_q(&mut self, port: ObjId, asserted: u32) {
        let _ = asserted;
        let Registry {
            cells, obs, shared, ..
        } = self;
        if cells.published(port.index()) != Some(port.gen()) {
            return;
        }
        cells.with_q_of(port, &mut |q| {
            let Some(word) = T::q_word(q) else {
                return;
            };
            if let Some((ol, sig)) = T::q_list(q) {
                *sig = word;
                obs.eval_in(&shared.recs, ol, None, port, true, word);
            }
        });
    }

    /// The bindings of `obj` are told its signals (`None`: it is gone), each port's list is brought up to date, and each port that lost or gained an
    /// entry is named in the answer and settled (once, after all its bindings of `obj`).
    fn cascade(&mut self, obj: ObjId, signals: Option<u32>, asserted: u32) {
        // (the object's bindings in one take of its lock, OSP4; a destroyed object's too; then each port's bindings of it, its list and its waiters in one
        // take of the port's second lock, `PORTQ`)
        let binds = self.binds_to_scratch(obj);
        let mut at = 0usize;
        while let Some(&(port, _)) = binds.get(at) {
            let mut end = at;
            while binds.get(end).is_some_and(|b| b.0 == port) {
                end = end.saturating_add(1);
            }
            self.port_units_add(end.saturating_sub(at) as u64);
            let changed = self.port_told(port, binds.iter_range(at, end), signals, asserted);
            if changed {
                self.port_changed(port);
            }
            at = end;
        }
        self.binds_scratch_back(binds);
    }

    /// The bindings `group` of `port` are told the signals of the object they name; the port's word is stored and its waiters notified, in one take of its
    /// second lock. Whether its ready list changed.
    fn port_told(
        &mut self,
        port: ObjId,
        group: crate::chunkvec::Iter<'_, (ObjId, u32)>,
        signals: Option<u32>,
        asserted: u32,
    ) -> bool {
        let Registry {
            cells, obs, shared, ..
        } = self;
        if cells.published(port.index()) != Some(port.gen()) {
            return false;
        }
        let mut changed = false;
        cells.with_q_of(port, &mut |q| {
            for &(_, slot) in group.clone() {
                changed |= T::q_binding_signals(q, slot, signals, asserted);
            }
            // (the negative control `fault-port-no-binder-wake`: a bound object's change does not settle the ports that bind it, so their waiters are never woken by it)
            if cfg!(feature = "fault-port-no-binder-wake") {
                return;
            }
            let Some(word) = T::q_word(q) else {
                return;
            };
            if let Some((ol, sig)) = T::q_list(q) {
                *sig = word;
                obs.eval_in(&shared.recs, ol, None, port, true, word);
            }
        });
        changed
    }

    /// A message whose first four bytes are `txid` was queued at channel end `end`, with `serial`: the calls waiting for that reply, if any, are woken
    /// (their registrations removed; the entry stays, with the serial, until the reply is read: `obs_call_taken`). One take of the end's lock; a caller
    /// that holds the end's slot already uses [`Observers::call_arrived_in`].
    pub fn obs_call_arrived(&mut self, end: ObjId, txid: u32, serial: u64) {
        if !self.obs.enabled {
            return;
        }
        let Registry {
            cells, obs, shared, ..
        } = self;
        cells.with(end.index(), &mut |s| {
            if s.gen == end.gen() {
                obs.call_arrived_in(&shared.recs, s, txid, serial);
            }
        });
    }

    /// The message with `serial` was taken from `end`'s queue (its first four bytes were `txid`): a call's entry for it is complete.
    pub fn obs_call_taken(&mut self, end: ObjId, txid: u32, serial: u64) {
        if !self.obs.enabled {
            return;
        }
        self.with_obj(end, |o| {
            if let Some(m) = o.call_map() {
                call_taken_in(m, txid, serial);
            }
        });
    }

    /// Is a reply with `txid` queued at `end` that a call's entry counted (so a call that registers now must not wait)?
    pub fn obs_call_replied(&self, end: ObjId, txid: u32) -> bool {
        self.with_obj(end, |o| {
            o.call_map_ref()
                .and_then(|m| m.get(&txid))
                .is_some_and(|e| e.queued > 0)
        })
        .unwrap_or(false)
    }

    /// The serial of the reply a call on `end` with `txid` received, if it has and it is still queued.
    pub fn obs_call_serial(&self, end: ObjId, txid: u32) -> Option<u64> {
        self.with_obj(end, |o| call_serial_in(o.call_map_ref(), txid))
            .flatten()
    }

    /// A handle to `obj` was removed (called by `handle_gone`): the observers registered through it are removed and woken (they return BAD_HANDLE); those
    /// registered through other handles to the object are untouched.
    pub(crate) fn obs_through(&mut self, obj: ObjId, table: u64, handle: u64) {
        if !self.obs.enabled {
            return;
        }
        let Some(port) = self.with_obj(obj, |o| o.is_port()) else {
            return;
        };
        let (index, gen) = (obj.index(), obj.gen());
        let of = ListOf { index, q: port };
        self.with_list(obj, port, &mut |obs, recs, ol, _, mut map| {
            let mut cur = ol.head;
            while cur != NIL {
                let Some(r) = recs.get(cur) else {
                    break;
                };
                let at = cur;
                cur = r.next;
                if r.on.is_some_and(|on| {
                    on.obj.gen() == gen && on.via.table == table && on.via.handle == handle
                }) {
                    obs.unregister_in(recs, ol, map.as_deref_mut(), at, of);
                    obs.collect_in(r.thread);
                }
            }
        });
    }

    /// The object in slot `index` was destroyed: every observer of it is removed and woken, and its bindings are told it is gone.
    pub(crate) fn obs_destroyed(&mut self, id: ObjId, q: Option<&mut T::Q>) {
        if !self.obs.enabled {
            return;
        }
        let drain = |obs: &mut Observers,
                     recs: &crate::obsrec::RecArena,
                     ol: &mut ObsList,
                     sig: &mut u32,
                     of: ListOf| {
            while ol.head != NIL {
                let head = ol.head;
                let thread = recs.thread(head);
                if obs.unregister_in(recs, ol, None, head, of).is_none() {
                    break;
                }
                if let Some(t) = thread {
                    obs.collect_in(t);
                }
            }
            *sig = 0;
        };
        let index = id.index();
        self.with_list(id, false, &mut |obs, recs, ol, sig, _| {
            drain(obs, recs, ol, sig, ListOf { index, q: false })
        });
        // (a port's waiters were with its ready list, taken out with it)
        if let Some((ol, sig)) = q.and_then(|q| T::q_list(q)) {
            let Registry { obs, shared, .. } = self;
            drain(obs, &shared.recs, ol, sig, ListOf { index, q: true });
        }
        // (a port that is gone has no waiters to consider: it leaves the answer, whose room is for the live ports)
        self.obs.out.ports.retain(|p| *p != id);
        // (the calls of the end went with its body)
        self.cascade(id, None, 0);
    }

    /// A port was destroyed (the room of the answer follows the live ports).
    pub(crate) fn obs_port_gone(&mut self) {
        self.obs.ports = self.obs.ports.saturating_sub(1);
    }

    // --- the lists ---

    /// Take record `rec` out of its object's list and its end's call map, in one take of the object's lock (whatever the slot's generation: a destroyed
    /// object's list is emptied this way); what it waited on.
    fn unregister(&mut self, rec: u32) -> Option<On> {
        let r = self.shared.recs.get(rec)?;
        let on = r.on?;
        let mut out = None;
        let of = ListOf {
            index: on.obj.index(),
            q: r.q,
        };
        // (the record was read with no lock; `unregister_in` checks, under the list's lock, that it is still on this list)
        self.with_list(on.obj, r.q, &mut |obs, recs, ol, _, map| {
            out = obs.unregister_in(recs, ol, map, rec, of);
        });
        out
    }

    /// Every thread that waits now: (thread, object, what for, through which handle), for the stall report and the audits.
    pub fn obs_registrations(&self) -> alloc::vec::Vec<(Tid, ObjId, ObsKind, Via)> {
        self.used_recs()
            .filter_map(|(_, r)| r.on.map(|on| (r.thread, on.obj, on.kind, on.via)))
            .collect()
    }

    /// The `wait-audit` check (W-SPEC amendment of 2026-12-04, item 5; WOB2): after a section, no observer that is still registered has a true predicate. A `Mask`
    /// observer's mask meets no bit of its object's stored word, and a `Call` has neither its peer gone nor its reply queued. (A `Poller` may: the port wakes one
    /// at a time and the poll passes the baton on, L21b.) An observer on a dead object is also a defect: its destruction wakes them all.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the `wait-audit` debug feature and the tests: the report is formatted text)
    pub fn obs_audit_waiting(&self) -> Result<(), alloc::string::String> {
        for (_, r) in self.used_recs() {
            let Some(on) = r.on else { continue };
            let Some(sig) = self.stored_signals(on.obj) else {
                return Err(alloc::format!("thread {} waits on a dead object", r.thread));
            };
            match on.kind {
                ObsKind::Mask(m) if sig & m != 0 => {
                    return Err(alloc::format!(
                        "thread {} waits for {m:#x} on {:?}, whose word is {:#x}, and was not woken",
                        r.thread,
                        on.obj,
                        sig
                    ));
                }
                ObsKind::Call(t)
                    if sig & abi::signals::PEER_CLOSED != 0 || self.obs_call_replied(on.obj, t) =>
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
        for i in 0..self.cells.len() {
            // (the slot's list, and a port's under its second lock)
            let port = self
                .at(i as u32, |s| s.obj.as_ref().is_some_and(|o| o.is_port()))
                .unwrap_or(false);
            let Some((sig, ol)) = self.at(i as u32, |s| (s.sig, s.ol)) else {
                continue;
            };
            let mut lists = alloc::vec![(sig, ol, false)];
            if port {
                let qs = self
                    .live_at(i)
                    .and_then(|id| self.with_q(id, |q| T::q_list(q).map(|(ol, sig)| (*sig, *ol))))
                    .flatten();
                if let Some((qsig, qol)) = qs {
                    if let Some(first) = lists.first_mut() {
                        first.0 = qsig;
                    }
                    lists.push((qsig, qol, true));
                }
            }
            let sig = lists.first().map_or(sig, |l| l.0);
            if let Some(id) = self.live_at(i) {
                if let Some(w) = self.derived_word(id) {
                    if w != sig {
                        return Err(alloc::format!(
                            "{id:?}: the stored word is {:#x}, its state derives {w:#x}",
                            sig
                        ));
                    }
                }
            }
            for (_, ol, q) in lists {
                listed = listed.saturating_add(self.audit_list(i, ol, q)?);
            }
        }
        if listed != self.obs.registered {
            return Err("the lists and the count disagree".into());
        }
        let waiting = self
            .used_recs()
            .filter(|(_, r)| {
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
        for i in 0..self.cells.len() {
            let Some(end) = self.live_at(i) else { continue };
            // (the end's map, copied under its lock: the chains are followed after it is let go)
            let ents: alloc::vec::Vec<(u32, CallEnt)> = self
                .with_obj(end, |o| {
                    o.call_map_ref()
                        .map(|m| m.iter().map(|(&t, &e)| (t, e)).collect())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            for (txid, ent) in ents {
                if ent.head == NIL && ent.queued == 0 {
                    return Err("an empty call entry".into());
                }
                let mut cur = ent.head;
                while cur != NIL {
                    match self.shared.recs.get(cur).filter(|_| cur < self.obs.used) {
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
                        None => {
                            return Err("the call map names a record that does not exist".into())
                        }
                    }
                    chained = chained.saturating_add(1);
                    if chained > self.obs.used as usize {
                        return Err("a call chain loops".into());
                    }
                    cur = self.shared.recs.cnext(cur);
                }
            }
        }
        if waiting != chained {
            return Err("the call map and the registrations disagree".into());
        }
        Ok(())
    }

    /// One list of slot `i` (`q`: kept under its second lock): every record on it is registered on that object, linked both ways, and the tail is right. How
    /// many it holds.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    fn audit_list(&self, i: usize, ol: ObsList, q: bool) -> Result<usize, alloc::string::String> {
        let mut listed = 0usize;
        let (mut cur, mut prev) = (ol.head, NIL);
        while cur != NIL {
            let Some(r) = self.shared.recs.get(cur).filter(|_| cur < self.obs.used) else {
                return Err("a list names a record that does not exist".into());
            };
            let Some(on) = r.on else {
                return Err(alloc::format!(
                    "thread {} is listed, not registered",
                    r.thread
                ));
            };
            if on.obj.index() as usize != i || r.q != q {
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
            if !self.is_alive(on.obj) {
                return Err(alloc::format!("thread {} waits on a dead object", r.thread));
            }
            listed = listed.saturating_add(1);
            prev = cur;
            cur = r.next;
            if listed > self.obs.used as usize {
                return Err("a list loops".into());
            }
        }
        if prev != ol.tail {
            return Err(alloc::format!("list {i} has the wrong tail"));
        }
        Ok(listed)
    }

    /// The records handed out so far, with their indexes (audits and reports).
    fn used_recs(&self) -> impl Iterator<Item = (u32, Rec)> + '_ {
        (0..self.obs.used).filter_map(|i| self.shared.recs.get(i).map(|r| (i, r)))
    }
}

/// What `Registry::with_list` runs on a list: the observers, the records, the list, its stored word and its end's call map.
/// What a mutation under [`Registry::with_pair_settled`] says of itself: its answer, whether it changed the object (a refusal settles nothing), the
/// signals of the object it asserted (WOB3) and the reply it queued on it (`(txid, serial)`: the calls waiting for it are woken in the same take).
/// What a mutation under [`Registry::with_pair_settled`] may reach of the registry while it holds the slots: its timers (a timer's clock and queues) and
/// its shared words (the IPC meter, moved in the take that queues or takes the bytes, so a reader's take never runs before the writer's add).
pub(crate) struct SettleCx<'a, T: Object> {
    pub timers: &'a crate::timer::TimerSet,
    pub shared: &'a crate::object::Shared<T>,
}

pub(crate) struct Settled<R> {
    pub out: R,
    pub changed: bool,
    pub asserted: u32,
    pub arrived: Option<(u32, u64)>,
}

/// Does the predicate of `kind` hold of an object whose stored word is `word` (and, for a `Call`, whose end's map is `map`)? What a waiter would be woken
/// for (`Observers::eval_in`, `call_arrived_in`): `obs_register` asks it under the list's lock, so a record is never appended to wait for what is already
/// true.
fn met(kind: ObsKind, word: u32, map: Option<&CallMap>) -> bool {
    match kind {
        ObsKind::Mask(m) | ObsKind::Poller(m) => word & m != 0,
        ObsKind::Call(txid) => {
            word & abi::signals::PEER_CLOSED != 0
                || map.and_then(|m| m.get(&txid)).is_some_and(|e| e.queued > 0)
        }
    }
}

/// Which list a record is unlinked from: the slot's index and whether it is the list kept under the second lock (a port's).
#[derive(Clone, Copy, Debug)]
struct ListOf {
    index: u32,
    q: bool,
}

type ListFn<'a> = dyn FnMut(&mut Observers, &crate::obsrec::RecArena, &mut ObsList, &mut u32, Option<&mut CallMap>)
    + 'a;

/// Take record `rec` (whose links are `prev` and `next`) off `list`: it is registered no more.
fn unlink(recs: &crate::obsrec::RecArena, list: &mut ObsList, rec: u32, prev: u32, next: u32) {
    if prev != NIL {
        recs.set_next(prev, next);
    } else {
        list.head = next;
    }
    if next != NIL {
        recs.set_prev(next, prev);
    } else {
        list.tail = prev;
    }
    recs.set_on(rec, None);
    recs.set_q(rec, false);
    recs.set_next(rec, NIL);
    recs.set_prev(rec, NIL);
}

/// Take `rec` out of the chain of `txid`'s entry in `map` (the entry goes when it has no waiter and no reply).
fn chain_remove_map(recs: &crate::obsrec::RecArena, map: &mut CallMap, txid: u32, rec: u32) {
    let next = recs.cnext(rec);
    let Some(head) = map.get(&txid).map(|e| e.head) else {
        recs.set_cnext(rec, NIL);
        return;
    };
    if head == rec {
        if let Some(e) = map.get_mut(&txid) {
            e.head = next;
        }
    } else {
        let mut cur = head;
        while cur != NIL {
            let after = recs.cnext(cur);
            if after == rec {
                recs.set_cnext(cur, next);
                break;
            }
            cur = after;
        }
    }
    recs.set_cnext(rec, NIL);
    call_tidy(map, txid);
}

/// `obs_call_taken` on the end's map in hand (its lock held).
pub fn call_taken_in(map: &mut CallMap, txid: u32, serial: u64) {
    let Some(e) = map.get_mut(&txid) else {
        return;
    };
    if e.serial == Some(serial) {
        e.serial = None;
    }
    // (a reply other than the one the entry remembers is read: one fewer is queued)
    e.queued = e.queued.saturating_sub(1);
    call_tidy(map, txid);
}

/// `obs_call_serial` on the end's map in hand (its lock held).
pub fn call_serial_in(map: Option<&CallMap>, txid: u32) -> Option<u64> {
    map.and_then(|m| m.get(&txid)).and_then(|e| e.serial)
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
    /// The records on `list` (an object's, its lock held) whose predicate `word` meets are taken off the list (and their call chains in `map`, the end's) and
    /// their threads collected. Takes no lock.
    #[inline(never)]
    fn eval_in(
        &mut self,
        recs: &crate::obsrec::RecArena,
        list: &mut ObsList,
        mut map: Option<&mut CallMap>,
        id: ObjId,
        q: bool,
        word: u32,
    ) {
        let of = ListOf {
            index: id.index(),
            q,
        };
        let mut cur = list.head;
        while cur != NIL {
            let Some(r) = recs.get(cur) else {
                break;
            };
            let at = cur;
            cur = r.next;
            let Some(on) = r.on else { continue };
            let hit = match on.kind {
                ObsKind::Mask(m) => word & m != 0,
                ObsKind::Poller(m) => {
                    word & m != 0 && {
                        if self.baton.contains(&id) {
                            false
                        } else if self.baton.len() < self.baton.capacity() {
                            self.baton.push(id);
                            true
                        } else {
                            true // (no room to remember it: wake this one, and the polls pass it on)
                        }
                    }
                }
                ObsKind::Call(_) => word & abi::signals::PEER_CLOSED != 0,
            };
            if hit {
                self.unregister_in(recs, list, map.as_deref_mut(), at, of);
                self.collect_in(r.thread);
            }
        }
    }

    /// Record `rec` (on `list`) off the list, and off its call chain in `map` (the end's); what it waited on. Takes no lock: the caller holds the list's.
    /// `of` names the list (`ListOf`): a record that is not registered on it (its `on` names another object, or the other of an object's two lists:
    /// a record read with no lock that has moved since) is left alone and `None` returned (OSP4 review, finding 6).
    fn unregister_in(
        &mut self,
        recs: &crate::obsrec::RecArena,
        list: &mut ObsList,
        map: Option<&mut CallMap>,
        rec: u32,
        of: ListOf,
    ) -> Option<On> {
        let r = recs.get(rec)?;
        let on = r.on?;
        if on.obj.index() != of.index || r.q != of.q {
            debug_assert!(
                false,
                "a record is unlinked from a list it is not on ({:?}, q {}, from slot {} q {})",
                on.obj, r.q, of.index, of.q
            );
            return None;
        }
        unlink(recs, list, rec, r.prev, r.next);
        self.registered = self.registered.saturating_sub(1);
        if let ObsKind::Call(txid) = on.kind {
            match map {
                Some(map) => chain_remove_map(recs, map, txid, rec),
                None => recs.set_cnext(rec, NIL),
            }
        }
        Some(on)
    }

    /// Record `rec` at the tail of `list`, registered. Takes no lock: the caller holds the list's.
    fn append_in(&mut self, recs: &crate::obsrec::RecArena, list: &mut ObsList, rec: u32) {
        let tail = list.tail;
        recs.set_prev(rec, tail);
        recs.set_next(rec, NIL);
        if tail != NIL {
            recs.set_next(tail, rec);
        } else {
            list.head = rec;
        }
        list.tail = rec;
        self.registered = self.registered.saturating_add(1);
    }

    /// `obs_call_arrived` with the end's slot in hand (its lock held): the calls waiting for `txid` are woken and the entry keeps the serial.
    pub fn call_arrived_in<T: Object>(
        &mut self,
        recs: &crate::obsrec::RecArena,
        slot: &mut Slot<T>,
        txid: u32,
        serial: u64,
    ) {
        if !self.enabled {
            return;
        }
        let Slot { ol, obj, .. } = slot;
        let Some(map) = obj.as_mut().and_then(|o| o.call_map()) else {
            return;
        };
        let Some(ent) = map.get_mut(&txid) else {
            return;
        };
        ent.queued = ent.queued.saturating_add(1);
        if ent.serial.is_none() {
            ent.serial = Some(serial); // (a second reply with the same number: the first stays the one a read by number finds)
        }
        let mut cur = core::mem::replace(&mut ent.head, NIL);
        while cur != NIL {
            let Some(r) = recs.get(cur) else {
                break;
            };
            let rec = cur;
            cur = r.cnext;
            recs.set_cnext(rec, NIL);
            // (off the list; the chain was emptied above, so the map is not looked at again)
            unlink(recs, ol, rec, r.prev, r.next);
            self.registered = self.registered.saturating_sub(1);
            self.collect_in(r.thread);
        }
    }

    fn collect_in(&mut self, thread: Tid) {
        if self.out.threads.len() < self.out.threads.capacity() {
            self.out.threads.push(thread);
        } else {
            debug_assert!(false, "the answer has room for every admitted thread");
            self.lost = self.lost.saturating_add(1);
        }
    }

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
