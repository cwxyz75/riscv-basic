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
use crate::obsrec::{On, Rec};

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
            self.with_slot(id, |s| s.sig = word);
        }
        Ok(())
    }

    /// Is the registry observing?
    pub fn observing(&self) -> bool {
        self.obs.enabled
    }

    /// The word `id`'s object shows now, worked out from its own state and its peer's (`Object::signal_word`): what the stored word is kept equal to.
    pub fn derived_word(&self, id: ObjId) -> Option<u32> {
        // (the object and its peer under their locks, the lower first: its word follows its peer's state)
        let peer = self.with_obj(id, |o| o.peer())?;
        match peer {
            Some(p) if p != id => self.with_pair(id, p, |o, peer| {
                o.map(|o| o.signal_word(peer.map(|p| &*p), &self.timers))
            }),
            _ => self.with_obj(id, |o| o.signal_word(None, &self.timers)),
        }
    }

    /// The stored signal word of `id` (None if it is gone). Meaningful once the registry observes.
    pub fn stored_signals(&self, id: ObjId) -> Option<u32> {
        self.with_slot(id, |s| s.sig)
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
        if !self.is_alive(obj) {
            return Ok(false);
        }
        if let ObsKind::Call(_) = kind {
            // (the room in the end's own map first, so a refusal changes nothing)
            self.with_obj(obj, |o| o.call_map().map_or(Ok(()), |m| m.reserve(1)))
                .unwrap_or(Ok(()))?;
        }
        self.obs_forget(thread);
        // (on the object's list, and a call in its end's map, in one take of its lock)
        let Registry {
            cells, obs, shared, ..
        } = self;
        let recs = &shared.recs;
        let mut done = false;
        cells.with(obj.index(), &mut |s| {
            if s.gen != obj.gen() || s.obj.is_none() {
                return;
            }
            recs.set_on(rec, Some(On { obj, kind, via }));
            obs.append_in(recs, s, rec);
            if let ObsKind::Call(txid) = kind {
                // (callers waiting for one number on one end are woken together: the entry chains them)
                if let Some(map) = s.obj.as_mut().and_then(|o| o.call_map()) {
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
            done = true;
        });
        Ok(done)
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
        let peer = self.with_obj(id, |o| o.peer()).flatten();
        self.settle_with_peer(id, peer, bits);
    }

    /// `settle_asserting` of `id`, whose peer (if it has one) the caller knows: the two words are worked out, stored and their lists evaluated in **one
    /// take** of the pair's locks (OSP4: one take per logical operation), and the bindings of either are told after it, the lower object's first.
    pub fn settle_with_peer(&mut self, id: ObjId, peer: Option<ObjId>, bits: u32) {
        if !self.obs.enabled {
            return;
        }
        let peer = peer.filter(|&p| p != id);
        let other = peer.unwrap_or(id);
        let (mine, theirs) = self.settle_words(id, peer, bits);
        let mut casc = [(id, mine), (other, theirs)];
        if peer.is_some_and(|p| p < id) {
            casc.swap(0, 1);
        }
        for (oid, r) in casc {
            if let Some((true, word, asserted)) = r {
                self.cascade(oid, Some(word), asserted);
            }
        }
    }

    /// `settle_with_peer`'s take: the words stored and the lists evaluated; `(watched, word, asserted)` of each (a frame of its own: KT13).
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn settle_words(
        &mut self,
        id: ObjId,
        peer: Option<ObjId>,
        bits: u32,
    ) -> (Option<(bool, u32, u32)>, Option<(bool, u32, u32)>) {
        let Registry {
            cells,
            obs,
            shared,
            timers,
            ..
        } = self;
        let recs = &shared.recs;
        // (the words, stored and evaluated under the pair's locks: `(watched, word, asserted)` of each)
        let other = peer.unwrap_or(id);
        crate::object::slot_pair(&**cells, id, other, |a, b| {
            let b = if peer.is_some() { b } else { None };
            let (wa, wb) = {
                let oa = a.as_ref().and_then(|s| s.obj.as_ref());
                let ob = b.as_ref().and_then(|s| s.obj.as_ref());
                (
                    oa.map(|o| o.signal_word(ob, timers)),
                    ob.map(|o| o.signal_word(oa, timers)),
                )
            };
            // (the lower object's list first, as two settles in order did)
            let mut rb = None;
            let lower_first = peer.is_none_or(|p| id < p);
            let mut one = |s: Option<&mut Slot<T>>, w: Option<u32>, oid: ObjId, bits: u32| {
                let (s, w) = (s?, w?);
                let rose = w & !s.sig;
                s.sig = w;
                obs.eval_in(recs, s, oid, w);
                Some((s.watchers > 0, w, (bits & w) | rose))
            };
            let ra = if lower_first {
                let ra = one(a, wa, id, bits);
                if let Some(p) = peer {
                    rb = one(b, wb, p, 0);
                }
                ra
            } else {
                if let Some(p) = peer {
                    rb = one(b, wb, p, 0);
                }
                one(a, wa, id, bits)
            };
            (ra, rb)
        })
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
        // (a port, or an object with no peer: one take of its lock; one with a peer is worked out against it, under the pair's)
        let peer = self.with_obj(id, |o| o.peer()).flatten();
        if let Some(p) = peer.filter(|&p| p != id) {
            let Registry {
                cells,
                obs,
                shared,
                timers,
                ..
            } = self;
            let r = crate::object::slot_pair(&**cells, id, p, |a, b| {
                let a = a?;
                let word = {
                    let ob = b.as_ref().and_then(|s| s.obj.as_ref());
                    a.obj.as_ref()?.signal_word(ob, timers)
                };
                let rose = word & !a.sig;
                a.sig = word;
                obs.eval_in(&shared.recs, a, id, word);
                Some((a.watchers > 0, word, (asserted & word) | rose))
            });
            if let Some((true, word, asserted)) = r {
                self.cascade(id, Some(word), asserted);
            }
            return;
        }
        let Registry {
            cells,
            obs,
            shared,
            timers,
            ..
        } = self;
        let mut r = None;
        cells.with(id.index(), &mut |s| {
            if s.gen != id.gen() {
                return;
            }
            let Some(word) = s.obj.as_ref().map(|o| o.signal_word(None, timers)) else {
                return;
            };
            let rose = word & !s.sig;
            s.sig = word;
            obs.eval_in(&shared.recs, s, id, word);
            r = Some((s.watchers > 0, word, (asserted & word) | rose));
        });
        if let Some((true, word, asserted)) = r {
            self.cascade(id, Some(word), asserted);
        }
    }

    /// The bindings of `obj` are told its signals (`None`: it is gone), each port's list is brought up to date, and each port that lost or gained an
    /// entry is named in the answer and settled (once, after all its bindings of `obj`).
    fn cascade(&mut self, obj: ObjId, signals: Option<u32>, asserted: u32) {
        // (the object's bindings in one take of its lock, OSP4; a destroyed object's too)
        let binds = self.binds_to_scratch(obj);
        let mut last: Option<ObjId> = None;
        let mut changed = false;
        for &(port, slot) in binds.iter() {
            self.port_units_add(1);
            if last != Some(port) {
                if let Some(lp) = last {
                    self.finish_port(lp, changed);
                }
                last = Some(port);
                changed = false;
            }
            changed |= self
                .with_obj(port, |o| o.binding_signals(slot, signals, asserted))
                .unwrap_or(false);
        }
        if let Some(lp) = last {
            self.finish_port(lp, changed);
        }
        self.binds_scratch_back(binds);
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

    /// `f` on `id`'s object under its lock, then, in the same take, the calls waiting for the reply `f` says it queued (`Some((txid, serial))`) are
    /// woken (`obs_call_arrived`): a write is one take of the end's lock (OSP4).
    pub(crate) fn with_obj_arrive<R>(
        &mut self,
        id: ObjId,
        f: impl FnOnce(&mut T) -> (R, Option<(u32, u64)>),
    ) -> Option<R> {
        let Registry {
            cells, obs, shared, ..
        } = self;
        let mut f = Some(f);
        let mut out = None;
        cells.with(id.index(), &mut |s| {
            if s.gen != id.gen() {
                return;
            }
            let (Some(o), Some(f)) = (s.obj.as_mut(), f.take()) else {
                return;
            };
            let (r, arrived) = f(o);
            if let Some((txid, serial)) = arrived {
                obs.call_arrived_in(&shared.recs, s, txid, serial);
            }
            out = Some(r);
        });
        out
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
        let mut cur = self.with_slot(obj, |s| s.ohead).unwrap_or(NIL);
        while cur != NIL {
            let Some(r) = self.shared.recs.get(cur) else {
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
        let mut cur = self.at(id.index(), |s| s.ohead).unwrap_or(NIL);
        while cur != NIL {
            let Some(r) = self.shared.recs.get(cur) else {
                break;
            };
            let slot = cur;
            cur = r.next;
            self.unregister(slot);
            self.collect(r.thread);
        }
        self.at(id.index(), |s| s.sig = 0);
        // (a port that is gone has no waiters to consider: it leaves the answer, whose room is for the live ports)
        self.obs.out.ports.retain(|p| *p != id);
        // (the calls of the end went with its body)
        self.cascade(id, None, 0);
    }

    /// A port was destroyed (the room of the answer follows the live ports).
    pub(crate) fn obs_port_gone(&mut self) {
        self.obs.ports = self.obs.ports.saturating_sub(1);
    }

    fn collect(&mut self, thread: Tid) {
        self.obs.collect_in(thread);
    }

    // --- the lists ---

    /// Take record `rec` out of its object's list and its end's call map, in one take of the object's lock (whatever the slot's generation: a destroyed
    /// object's list is emptied this way); what it waited on.
    fn unregister(&mut self, rec: u32) -> Option<On> {
        let on = self.shared.recs.get(rec)?.on?;
        let Registry {
            cells, obs, shared, ..
        } = self;
        let mut out = None;
        cells.with(on.obj.index(), &mut |s| {
            out = obs.unregister_in(&shared.recs, s, rec);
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
            let Some(sig) = self.with_slot(on.obj, |s| s.sig) else {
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
            let Some((sig, ohead, otail)) = self.at(i as u32, |s| (s.sig, s.ohead, s.otail)) else {
                continue;
            };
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
            let (mut cur, mut prev) = (ohead, NIL);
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
            if prev != otail {
                return Err(alloc::format!("list {i} has the wrong tail"));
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

    /// The records handed out so far, with their indexes (audits and reports).
    fn used_recs(&self) -> impl Iterator<Item = (u32, Rec)> + '_ {
        (0..self.obs.used).filter_map(|i| self.shared.recs.get(i).map(|r| (i, r)))
    }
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
    /// `eval_list` with the object's slot in hand (its lock held): the records on its list whose predicate `word` meets are taken off the list (and their call
    /// chains) and their threads collected. Takes no lock.
    #[inline(never)]
    fn eval_in<T: Object>(
        &mut self,
        recs: &crate::obsrec::RecArena,
        slot: &mut Slot<T>,
        id: ObjId,
        word: u32,
    ) {
        let mut cur = slot.ohead;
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
                self.unregister_in(recs, slot, at);
                self.collect_in(r.thread);
            }
        }
    }

    /// Record `rec` (on `slot`'s list) off the list, and off its call chain in the end's map; what it waited on. Takes no lock: the caller holds the slot's.
    fn unregister_in<T: Object>(
        &mut self,
        recs: &crate::obsrec::RecArena,
        slot: &mut Slot<T>,
        rec: u32,
    ) -> Option<On> {
        let r = recs.get(rec)?;
        let on = r.on?;
        let (prev, next) = (r.prev, r.next);
        if prev != NIL {
            recs.set_next(prev, next);
        } else {
            slot.ohead = next;
        }
        if next != NIL {
            recs.set_prev(next, prev);
        } else {
            slot.otail = prev;
        }
        recs.set_on(rec, None);
        recs.set_next(rec, NIL);
        recs.set_prev(rec, NIL);
        self.registered = self.registered.saturating_sub(1);
        if let ObsKind::Call(txid) = on.kind {
            if let Some(map) = slot.obj.as_mut().and_then(|o| o.call_map()) {
                chain_remove_map(recs, map, txid, rec);
            } else {
                recs.set_cnext(rec, NIL);
            }
        }
        Some(on)
    }

    /// Record `rec` at the tail of `slot`'s list, registered. Takes no lock: the caller holds the slot's.
    fn append_in<T>(&mut self, recs: &crate::obsrec::RecArena, slot: &mut Slot<T>, rec: u32) {
        let tail = slot.otail;
        recs.set_prev(rec, tail);
        recs.set_next(rec, NIL);
        if tail != NIL {
            recs.set_next(tail, rec);
        } else {
            slot.ohead = rec;
        }
        slot.otail = rec;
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
        let Some(map) = slot.obj.as_mut().and_then(|o| o.call_map()) else {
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
            let (prev, next) = (r.prev, r.next);
            if prev != NIL {
                recs.set_next(prev, next);
            } else {
                slot.ohead = next;
            }
            if next != NIL {
                recs.set_prev(next, prev);
            } else {
                slot.otail = prev;
            }
            recs.set_on(rec, None);
            recs.set_next(rec, NIL);
            recs.set_prev(rec, NIL);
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
