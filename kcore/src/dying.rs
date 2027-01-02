//! A call's dying list (ORG1, OD326, `work/ORG1.md`): the destruction of an object without a list the registry shares.
//!
//! **The scheme.** When a reference given up takes an object's count to 0 ([`Dying::release`]) the object is taken out of its slot, its generation moves on and it
//! is published not live (as ever), and the destruction is **begun** in that call's context: the observers told, the port's queue and bindings, the meter, the job's
//! credit, the peer told (in the take that takes the body out, as the hot path does), the timer's queue left. What is left of it is the references the body holds
//! (a channel's queued handles, which another object's count each is) and, for a kind whose going is its owner's work (`Object::needs_cleanup`), the cleanup itself.
//! An object with neither is gone at once: its slot goes to the epoch retire and the body is dropped. An object with either keeps its **body in its slot**
//! (generation moved on, count 0, published not live: no id names it) and the slot goes on the list of the call that took the count down, linked through the
//! slot's own word ([`crate::object::Aux`]`::dlink`): the list is the call's alone, so it needs no lock and no room (KT9: nothing is pushed anywhere that needs
//! allocation).
//!
//! **Paying** ([`Dying::pay`]): take the top slot's references out of its body a few at a time (`Object::take_held`), and for each leave the queues
//! (`Shared::infl_out`, IF1) and release it, which may push the object it names on this list in turn; a body that holds no more is finished: its slot goes
//! to the epoch retire and the body is dropped (after the slot's lock; a channel end's queue of more than `INLINE_DROP_MSGS` messages is freed first, `Object::shed`, up to `BATCH` messages a step under the slot's lock, KLIM6), or, for a kind with a cleanup, it moves to the **ready** list. **The cleanup**
//! ([`Dying::take_cleanup`]) hands one ready body to the caller, who runs the owner's work with **no lock held**, in its own context (the destroyer's: nothing
//! runs on an unrelated call's tail). A call returns only with its list empty ([`Dying::is_empty`]).
//!
//! The list is plain data (three words), so a thread keeps it between its sections and the registry holds it only while a section of that thread runs
//! (`Registry::install_dying`). Everything here runs over a [`DyEnv`], shared references and the caller's own answer, so two calls pay two lists at once.

use crate::job::JobId;
use crate::object::{
    at_in, bound_remove_in, take_out, with_slot_in, Link, ObjId, Object, Shared, Taken, GEN_LAST,
    NIL,
};
use crate::observe::{Answer, Settled, View};

/// How many references one look at a body takes out of it (a frame's array: bounded, no allocation).
const BATCH: usize = 16;
/// The bindings a destroyed port's slice frees at once (their buffer is a frame of its own: KT13).
const WATCHED: usize = 4;

/// The slots a destroyed port frees with its destruction (its bindings leaving their objects' lists, its slab dropped): a port with more keeps its body for the slices
/// of [`Dying::pay`], as a channel end's queue of more than `INLINE_DROP_MSGS` messages does (IPK4).
pub(crate) const INLINE_PORT_SLOTS: usize = 128;

/// What a destruction reaches beyond the slots (shared references and the caller's own state): see the module.
pub struct DyEnv<'a, T: Object> {
    /// The registry's shared part (the cells, the counters).
    pub shared: &'a Shared<T>,
    /// The timers (a destroyed timer leaves its queue and the CPU list).
    pub timers: &'a crate::timer::TimerSet,
    /// The caller's answer: the wakes the destruction makes (observers, a peer's waiters).
    pub ans: &'a mut Answer,
    /// A destroyed charged object's credit `(job, queued bytes, record bytes)`, made at once (LGS3).
    pub credit: &'a dyn Fn(JobId, usize, u64),
    /// A destroyed object with a `track_key` (a memory-pressure object) leaves the list of the job that pays for it (ORG2, K18: the job tree holds it).
    pub unlist: &'a dyn Fn(JobId, ObjId),
    /// A survivor watched for its peer's death was told, `(kind, tag)` of its watch (KLIM10): the owner puts what the tag names where its reaper will find it, with
    /// no allocation and no wait (a job's exception channel: the job is pushed on the heads' stack of closed channels). Called before the kind's count is bumped.
    pub watch_told: &'a dyn Fn(usize, u64),
}

impl<T: Object> DyEnv<'_, T> {
    fn view(&mut self) -> View<'_, T> {
        View::new(self.shared, self.timers, &mut *self.ans)
    }

    /// A destroyed object leaves the list of its job's pressure objects and its timer its queue (a removal never allocates).
    fn untrack(&mut self, obj: &T, id: ObjId, job: Option<JobId>) {
        if obj.track_key().is_some() {
            (self.unlist)(job.unwrap_or(JobId::ROOT), id);
        }
        // (OF1: a timer leaves its hart's queue in the take that destroys it, so no expiry can name a destroyed object; nothing allocates)
        if let Some(t) = obj.timer() {
            self.timers.destroy(id, t);
        }
        if let (Some(c), Some(qs)) = (obj.clock_cell(), self.timers.queues()) {
            qs.clock_retire(c);
        }
    }
}

/// What one [`Dying::step`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepOut {
    /// References released and destructions finished (the unit of the budget).
    pub units: usize,
    /// References or bodies still wait on the list to be paid (more steps to make).
    pub more: bool,
    /// A body that needs its owner's cleanup was handed out (`out` of the step is filled).
    pub cleanup: bool,
    /// The kinds of watched peer (`CLOSE_PAGER`, `CLOSE_JOB_EXC`) whose peer this list's destructions destroyed: bit `1 << kind`. The kernel's payer
    /// passes it on with no lock held (OMM1 queues the pager's death there); the reapers look at the counters (`Shared::dead_peers_take`).
    pub dead_peers: u8,
}

/// A call's list of destructions begun and not finished (see the module). Plain data: the slots are in the registry's cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dying {
    /// The top of the list of slots whose body still holds references (or has not been looked at since they went).
    head: u32,
    /// The top of the list of slots that wait for their owner's cleanup, the references paid.
    ready: u32,
    /// The watched peers this list destroyed since a step last said (`StepOut::dead_peers`).
    dead: u8,
}

impl Default for Dying {
    fn default() -> Self {
        Dying::new()
    }
}

/// What the first take of a release found.
enum First<T> {
    Dropped,
    Peer(ObjId),
    Taken(Taken<T>),
}

/// What the pair's take of a release found.
enum PeerTake<T> {
    Dropped,
    Taken(Taken<T>, Option<(usize, u64)>),
}

impl Dying {
    /// An empty list.
    pub const fn new() -> Dying {
        Dying {
            head: NIL,
            ready: NIL,
            dead: 0,
        }
    }

    /// Nothing on the list, ready bodies included: the call may return.
    pub fn is_empty(&self) -> bool {
        self.head == NIL && self.ready == NIL
    }

    /// References or finishes are still to pay (a bounded section's pay).
    pub fn pending(&self) -> bool {
        self.head != NIL
    }

    /// A body waits for its owner's cleanup (`take_cleanup`).
    pub fn has_ready(&self) -> bool {
        self.ready != NIL
    }

    /// The list as three words (a thread's record keeps it between its sections).
    pub fn to_words(self) -> [u32; 3] {
        [self.head, self.ready, u32::from(self.dead)]
    }

    /// The list from its words (`to_words`).
    pub fn from_words(w: [u32; 3]) -> Dying {
        Dying {
            head: w[0],
            ready: w[1],
            dead: u8::try_from(w[2]).unwrap_or(0),
        }
    }

    /// Nothing to pay and no watched peer's death to tell of: the call may return with nothing done (a destruction the call finished at once leaves the list empty and
    /// the death's bit set).
    pub fn is_quiet(&self) -> bool {
        self.is_empty() && self.dead == 0
    }

    /// The watched peers the list's destructions destroyed since the last call, as `StepOut::dead_peers`.
    pub fn take_dead_peers(&mut self) -> u8 {
        core::mem::take(&mut self.dead)
    }

    /// Hand the whole list to the registry, for [`Dying::adopt`] by a thread that may pay it (HR2: a thread that has given back its charge takes no
    /// section). No lock and no room.
    pub fn orphan<T: Object>(&mut self, shared: &Shared<T>) {
        shared.orphan_push(false, core::mem::replace(&mut self.head, NIL));
        shared.orphan_push(true, core::mem::replace(&mut self.ready, NIL));
        shared.orphan_note_dead(self.take_dead_peers());
    }

    /// Take every list handed over onto this one.
    pub fn adopt<T: Object>(&mut self, shared: &Shared<T>) {
        for ready in [false, true] {
            let mut next = shared.orphan_take(ready);
            while next != NIL {
                let i = next;
                next = shared.link(i, Link::Dying);
                if ready {
                    self.push_ready(shared, i);
                } else {
                    self.push_head(shared, i);
                }
            }
        }
        self.dead |= shared.orphan_take_dead();
    }

    /// One reference to `id` is given up (a closed handle's, a message's handle, a held body's). The count goes down in one take of the slot's lock; the last
    /// one begins the destruction ([`Dying::begin`]), in the take of the pair's locks for an end with a peer, in which the survivor is told (its word and
    /// observers settle in that take, as the hot path's destruction does), so no moment shows the end gone and its peer not told. A stale id is skipped.
    /// Pushes onto this list what the destruction leaves; allocates nothing.
    pub fn release<T: Object>(&mut self, env: &mut DyEnv<'_, T>, id: ObjId) {
        let cells = env.shared.cells();
        let first = with_slot_in(cells, id, |s| {
            if s.refs > 1 {
                s.refs = s.refs.saturating_sub(1);
                return First::Dropped;
            }
            let peer = s.obj.as_ref().and_then(|o| o.peer()).filter(|&p| p != id);
            match peer {
                Some(p) => First::Peer(p),
                None => First::Taken(take_out(s)),
            }
        });
        match first {
            None => {}
            Some(First::Dropped) => env.shared.note_drop(),
            Some(First::Taken(t)) => self.begin(env, id, &mut Some(t)),
            Some(First::Peer(p)) => match take_with_peer(env, id, p) {
                None => {}
                Some(PeerTake::Dropped) => env.shared.note_drop(),
                Some(PeerTake::Taken(t, watch)) => {
                    self.begin(env, id, &mut Some(t));
                    self.peer_told(env, watch);
                }
            },
        }
    }

    /// The peer of a destroyed object is told (the objects a sweep dooms: their peer is not in the take that dooms them): its word and observers settle.
    pub(crate) fn tell_peer<T: Object>(&mut self, env: &mut DyEnv<'_, T>, peer: ObjId) {
        let watch = env
            .view()
            .with_pair_settled(peer, None, |cx, s, _| match s.obj.as_mut() {
                Some(p) => {
                    let watch = p.close_watch();
                    p.peer_destroyed(cx.shared.lent_wanted(peer));
                    Settled {
                        out: Some(watch),
                        changed: true,
                        asserted: 0,
                        arrived: None,
                    }
                }
                None => Settled {
                    out: None,
                    changed: false,
                    asserted: 0,
                    arrived: None,
                },
            })
            .flatten()
            .flatten();
        self.peer_told(env, watch);
    }

    /// A survivor watched for its peer's death was told (ORG1, KSC4): counted for its owner's reaper, after the survivor's word was stored (a reaper that
    /// swaps the counter then finds the death in the object), and noted in this list's own mask.
    fn peer_told<T: Object>(&mut self, env: &mut DyEnv<'_, T>, watch: Option<(usize, u64)>) {
        if let Some((kind, tag)) = watch {
            // (the entry first, the count after: a reaper that swaps the count finds the entry)
            (env.watch_told)(kind, tag);
            // (a pager's death is listed by `watch_told`, not counted: AVR1)
            if (kind < crate::object::CLOSE_KINDS && env.shared.dead_peer_bump(kind))
                || kind == crate::object::CLOSE_PAGER
            {
                // (a pager's bit tells the payer of this list, and no other, to carry the death out: `StepOut::dead_peers`)
                self.dead |= 1u8.checked_shl(kind as u32).unwrap_or(0);
            }
        }
    }

    /// An object whose last reference went (`taken`: out of its slot, generation moved on): begin its destruction in this call. Everything that does not
    /// wait for the references the body holds is done here, in the order the registry always had: published not live, a port's queue and bindings taken
    /// out and the observers woken, the meter and the job's credit, the timer's queue. An object that holds no references and needs no cleanup is gone: its
    /// slot goes to the epoch retire. Any other keeps its body in its slot, on this list. A frame of its own (KT13: a body is large).
    #[inline(never)]
    pub(crate) fn begin<T: Object>(
        &mut self,
        env: &mut DyEnv<'_, T>,
        id: ObjId,
        taken: &mut Option<Taken<T>>,
    ) {
        // (the body is read where it lies and moved out of the caller's option once, at the end: a by-value argument is a copy of it in this frame, and
        // another into the slot's closure, KT13)
        let Some(t) = taken.as_mut() else {
            return;
        };
        let (job, retire, gen) = (t.1, t.2, t.3);
        let obj = &mut t.0;
        let shared = env.shared;
        let cells = shared.cells();
        // (the port's queue, with the bytes it is charged, is let go in the frame that took it: it is not kept across the rest, except the slots of a big port, which
        // the body keeps for the dying list's slices)
        let q_charged = begin_unpublish(env, id, obj, gen);
        // (KLIM11: the object leaves its job's lists **before** the credit, which gives back the use that keeps the job's record: a record freed with a list
        // still naming this object would meet a late removal on a free slot)
        env.untrack(obj, id, job);
        if let Some(job) = job {
            (env.credit)(
                job,
                obj.charged_bytes().saturating_add(q_charged),
                obj.record_bytes(),
            );
        }
        obj.for_each_watched(&mut |o, slot| bound_remove_in(cells, o, id, slot));
        let holds = obj.held_count() > 0 || obj.shell_units() > 0;
        if !holds && !obj.needs_cleanup() {
            shared.release_slot(id.index(), retire);
            return;
        }
        // (the body stays: the slot is the call's until it is paid, and no id names it; the object is gone for the count)
        shared.live_dec();
        shared.note_shell_begun(obj.held_count());
        park_body(cells, id.index(), taken);
        if holds {
            self.push_head(shared, id.index());
        } else {
            self.push_ready(shared, id.index());
        }
    }

    fn push_head<T: Object>(&mut self, shared: &Shared<T>, i: u32) {
        shared.set_link(i, Link::Dying, self.head);
        self.head = i;
    }

    fn push_ready<T: Object>(&mut self, shared: &Shared<T>, i: u32) {
        shared.set_link(i, Link::Dying, self.ready);
        self.ready = i;
    }

    /// Pay the references of the list: up to `budget` units, a unit being one reference released or one body finished. Never runs an owner's cleanup (a
    /// section may call it): a body that needs one moves to the ready list. Returns the units made.
    pub fn pay<T: Object>(&mut self, env: &mut DyEnv<'_, T>, budget: usize) -> usize {
        let mut units = 0usize;
        if self.head != NIL {
            env.shared.note_slice();
        }
        while units < budget && self.head != NIL {
            let i = self.head;
            let want = budget.saturating_sub(units).clamp(1, BATCH);
            let mut buf = [ObjId::from_parts(0, 0); BATCH];
            let mut slots = 0usize;
            let mut n = 0usize;
            // (nothing taken, but work done: references remain past what one call looks at, or messages were freed and more remain: KLIM6)
            let mut more = false;
            let cells = env.shared.cells();
            at_in(cells, i, |s| {
                if let Some(o) = s.obj.as_mut() {
                    if let Some(window) = buf.get_mut(..want) {
                        n = o.take_held(window);
                    }
                }
            });
            if n == 0 {
                // (a destroyed port's slots, IPK4, and what else the body sheds; a frame of its own for the bindings' buffer)
                (slots, more) = Self::pay_slots(env, i, want);
            }
            if n == 0 {
                units = units.saturating_add(slots.max(1));
                if !more {
                    self.finish(env, i);
                }
                continue;
            }
            for &r in buf.iter().take(n) {
                // (the reference leaves the queues, IF1: its in-flight count goes down in this step, and the reference is the list's until released)
                env.shared.infl_out(r);
                self.release(env, r);
            }
            env.shared.note_refs_paid(n);
            units = units.saturating_add(n);
        }
        units
    }

    /// One slice of the body in slot `i` that holds no references to take: a destroyed port's slots (each binding leaves its object's list, in a take of the object's
    /// lock with no lock of the port's slot held), then what the body sheds. Returns the units of slots freed and whether work remains (a frame of its own: KT13).
    #[inline(never)]
    fn pay_slots<T: Object>(env: &mut DyEnv<'_, T>, i: u32, want: usize) -> (usize, bool) {
        // (`(bound object, the port, the binding's slot)` of the bindings the slots held)
        let mut watched = [(ObjId::from_parts(0, 0), ObjId::from_parts(0, 0), 0u32); WATCHED];
        let (mut slots, mut nw) = (0usize, 0usize);
        let mut more = false;
        at_in(env.shared.cells(), i, |s| {
            if let Some(o) = s.obj.as_mut() {
                if let Some(window) = watched.get_mut(..want.min(WATCHED)) {
                    (slots, nw) = o.take_watched(window);
                }
                more = slots > 0 || o.held_count() > 0 || o.shed(BATCH);
            }
        });
        for &(o, port, slot) in watched.iter().take(nw) {
            bound_remove_in(env.shared.cells(), o, port, slot);
        }
        (slots, more)
    }

    /// The top slot's body holds no more references: its destruction is finished. A kind with a cleanup goes to the ready list; any other leaves: the
    /// slot to the epoch retire, the body dropped after the slot's lock.
    fn finish<T: Object>(&mut self, env: &mut DyEnv<'_, T>, i: u32) {
        let shared = env.shared;
        self.head = shared.link(i, Link::Dying);
        // (negative control `fault-dying-leak-shell`: every fourth finished body is left in its slot, on no list: out of `live`, the meter and the ledger,
        // so only the shells outstanding show it)
        #[cfg(feature = "fault-dying-leak-shell")]
        if i % 4 == 0 {
            return;
        }
        let mut gone = None;
        let mut retire = false;
        let mut cleanup = false;
        at_in(shared.cells(), i, |s| {
            retire = s.gen > GEN_LAST;
            if s.obj.as_ref().is_some_and(|o| o.needs_cleanup()) {
                cleanup = true;
            } else {
                gone = s.obj.take();
            }
        });
        if cleanup {
            self.push_ready(shared, i);
            return;
        }
        shared.retire_slot(i, retire);
        shared.note_shell_ended();
        drop(gone);
    }

    /// Hand out one body that waits for its owner's cleanup (`out`), its slot released: the caller runs the owner's work with no lock held. False when
    /// none waits.
    pub fn take_cleanup<T: Object>(&mut self, env: &mut DyEnv<'_, T>, out: &mut Option<T>) -> bool {
        if self.ready == NIL {
            return false;
        }
        let shared = env.shared;
        let i = self.ready;
        self.ready = shared.link(i, Link::Dying);
        let mut retire = false;
        at_in(shared.cells(), i, |s| {
            retire = s.gen > GEN_LAST;
            *out = s.obj.take();
        });
        shared.retire_slot(i, retire);
        shared.note_shell_ended();
        out.is_some()
    }

    /// One slice of the call's payment (`budget` units): the references, then one ready cleanup handed out in `out`.
    pub fn step<T: Object>(
        &mut self,
        env: &mut DyEnv<'_, T>,
        budget: usize,
        out: &mut Option<T>,
    ) -> StepOut {
        let units = self.pay(env, budget);
        let cleanup = !self.pending() && self.take_cleanup(env, out);
        StepOut {
            units,
            more: !self.is_empty(),
            cleanup,
            dead_peers: self.take_dead_peers(),
        }
    }
}

/// The first half of [`Dying::begin`]: the slot published not live, a port's queue taken out and its observers and bindings told, and the queue's charge (what
/// `begin` gives back). A port with more than [`INLINE_PORT_SLOTS`] slots keeps them in its body (`Object::adopt_q`), and its bindings leave their objects' lists, and
/// its slots are freed, in the slices of [`Dying::pay`] (IPK4); a smaller one is finished here. A frame of its own (KT13).
#[inline(never)]
fn begin_unpublish<T: Object>(env: &mut DyEnv<'_, T>, id: ObjId, obj: &mut T, gen: u64) -> usize {
    let shared = env.shared;
    let cells = shared.cells();
    cells.publish(id.index(), gen, false);
    let port = obj.is_port();
    let mut q = T::Q::default();
    if port {
        // (the stamp is cleared in the take that empties it: no later user of the second lock reaches a destroyed port's state)
        cells.with_qcell(id.index(), &mut |c| q = c.close());
    }
    env.view().destroyed(id, Some(&mut q));
    let charged = T::q_charged(&q);
    if !(port && T::q_units(&q) > INLINE_PORT_SLOTS && obj.adopt_q(id, &mut q)) {
        T::q_for_each_watched(&q, &mut |o, slot| bound_remove_in(cells, o, id, slot));
    }
    charged
}

/// The body of a destruction that keeps its slot moved into it, out of the caller's option (a frame of its own: the temporaries of the move are not part of
/// `Dying::begin`'s, KT13).
#[inline(never)]
fn park_body<T: Object>(
    cells: &dyn crate::object::SlotCells<T>,
    index: u32,
    taken: &mut Option<Taken<T>>,
) {
    at_in(cells, index, |s| s.obj = taken.take().map(|t| t.0));
}

/// The pair's take of a release (a frame of its own: KT13): the count looked at again, and the end taken out with the survivor told and settled in the same
/// take (`Object::peer_destroyed`), its watch (KSC4) returned for the counter.
#[inline(never)]
fn take_with_peer<T: Object>(
    env: &mut DyEnv<'_, T>,
    id: ObjId,
    peer: ObjId,
) -> Option<PeerTake<T>> {
    let no = |out| Settled {
        out,
        changed: false,
        asserted: 0,
        arrived: None,
    };
    env.view().with_pair_settled(id, Some(peer), |cx, a, b| {
        if a.refs > 1 {
            a.refs = a.refs.saturating_sub(1);
            return no(PeerTake::Dropped);
        }
        let watch = b.and_then(|b| b.obj.as_mut()).and_then(|o| {
            let w = o.close_watch();
            o.peer_destroyed(cx.shared.lent_wanted(peer));
            w
        });
        Settled {
            out: PeerTake::Taken(take_out(a), watch),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    })
}
