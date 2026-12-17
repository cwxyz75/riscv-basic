//! Vector routes (IOMMU7; IOMMU-SPEC 8.2 to 8.5, 6.2, 10.6; invariants IO9, IO10, IO11, D5): the kernel's half of a granted MSI vector,
//! under the object lock (`OBJ`) with the interrupt identities (`kcore::msiid`) and the interrupt objects (`kcore::ipc`).
//!
//! A granted vector is: a valid MRIF entry of its domain's MSI page table and an interrupt file of its own in kernel memory (the
//! store's half, `kcore::iodomain`, under `IOMMU`); an identity on a hart, named as the entry's notice target; and an interrupt object
//! of the kind vector. This module keeps the route (which identities the vector has, which one the entry names, which object it
//! signals) and runs the protocol of 8.5 on the file. Every step here is one critical section; the caller (`ksys::iodomain`, the
//! kernel's interrupt path, the host models) waits for the fences in between with no lock held.
//!
//! * **Grant**: `grant_begin` (a route and an identity on the online hart with the fewest routes: opened here if that is the calling
//!   hart, else asked of its hart), `grant_ready` (the identity is open), `grant_write` (the entry, under `IOMMU`: `IoDomains::
//!   vector_grant`), the fence, `fenced`, then `attach` (the object, and the file armed).
//! * **Notice** (`notice`, the interrupt path, no other lock): the object is fired at most once per pending bit of the file's identity 1.
//! * **Acknowledge** (`ack`): the file's stray bits taken and counted (8.4), then re-armed; a bit that came meanwhile fires again.
//! * **Move** (`move_here` or a hart's evacuation, then `retarget_begin`, the fence, `fenced`): the old identity stays routed to the
//!   vector (`Slot::Moved`) until the fence after the entry's rewrite, and only then is it retired (IO10).
//! * **Revoke** (`revoke_begin` at the object's last handle, the fence, `revoke_end`) and **destruction** (`domain_gone` after the
//!   destruction's fence): the identities end only after the fence, are retired by their harts, and the route's charge is given back
//!   when the last one is free (`retired`, `take_spent`).
//!
//! **Indexes** (IOL5; all under the route table's lock, sized at boot, nothing allocates afterwards): every walk the vectors' steps make is of the routes it is about, not
//! of the table. A route is on the list of its domain's routes (`DomRoutes`: a domain's teardown walks its own routes, and the count of them is kept), and on the list of its
//! state (the free routes a queue, the spent ones a stack, the revoking ones a doubly linked list); the counts of the states are kept. A route's identities are the list
//! `MsiIds` keeps (`places_of`). Each link is a `u32` route number, `NONE` for no route.
//!
//! The kernel touches a vector's file only while its route is Live (granted, not revoked, its domain not destroyed), and only with
//! atomic operations: the store frees the file after the fence that follows the route's end.

use crate::deferred::PendingSet;
use crate::iodomain::{DomDir, DomainId, Io, IoError, Ticket, VECTOR_DATA};
use crate::ipc::{self, VectorRef};
use crate::job::JobId;
use crate::msiid::{MsiIds, Place, Route, Slot};
use crate::object::ObjId;
use crate::sync::{fence, AtomicU64, Ordering};
use alloc::sync::Arc;
use alloc::vec::Vec;
#[cfg(feature = "count-visits")]
use core::sync::atomic::AtomicU64 as StdAtomicU64;
use iommucore::msi::Mrif;
use iommucore::{PhysMem64, Regs, TableFrames};

/// The harts' interrupt files, as the vector steps see them (the kernel's `aia`, or a host model).
pub trait Harts {
    /// The calling hart's interrupt file (`None`: the IMSIC does not list it).
    fn here(&self) -> Option<u16>;
    /// May routes be placed on file `f` (its hart started and online)?
    fn usable(&self, f: u16) -> bool;
    /// Is file `f`'s hart going offline, or offline (no route is moved onto it)?
    fn leaving(&self, f: u16) -> bool;
    /// Open identity `id` of the calling hart's file (a stale pending bit is cleared first).
    fn open_here(&mut self, id: u16);
    /// Ask the hart of file `f` to do its work in its file (open Opening identities, close and retire Retiring ones).
    fn ask(&mut self, f: u16);
    /// The physical address of file `f`'s page: a notice's target (8.2).
    fn file_page(&self, f: u16) -> u64;
}

/// The route entries the walks of [`Vectors`] have visited since the process began (feature `count-visits`, host tests): a domain's teardown visits its own routes and
/// no others, whatever the table's size (IOL5).
#[cfg(feature = "count-visits")]
static STEPS: StdAtomicU64 = StdAtomicU64::new(0);

/// See [`STEPS`].
#[cfg(feature = "count-visits")]
pub fn steps() -> u64 {
    STEPS.load(core::sync::atomic::Ordering::Relaxed)
}

#[inline(always)]
fn step() {
    #[cfg(feature = "count-visits")]
    STEPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// No link: the end of a list.
const NONE: u32 = u32::MAX;

/// The state of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RState {
    Free,
    /// Granted, the entry not yet fenced (no object yet).
    Granting,
    /// Granted and fenced: its object fires.
    Live,
    /// Its entry is invalid and the fence (the route's ticket) is outstanding.
    Revoking,
    /// Revoked or its domain destroyed, after the fence: its identities are retiring.
    Dead,
    /// Every identity is free again: the charge is to be given back (`take_spent`).
    Spent,
    /// A fence of the vector was abandoned (IO8): its identities are never retired, its charge stays.
    Leaked,
}

#[derive(Clone, Copy)]
struct VecRoute {
    gen: u32,
    state: RState,
    obj: Option<ObjId>,
    domain: u64,
    index: u16,
    file: u64,
    job: JobId,
    /// The identity the entry names once its fence is done.
    named: Option<Place>,
    /// The identity an entry write in flight names (a grant's or a move's).
    target: Option<Place>,
    /// A grant's or a move's entry write is in flight: one at a time.
    busy: bool,
    /// The first `object_wait` or `interrupt_ack` placed it (8.5).
    placed: bool,
    /// The next and the previous route of the same domain (`DomRoutes`' list), and the next and previous in the list of the route's state (the free queue, the
    /// spent stack, the revoking list): `NONE` at the ends and for a route on no list.
    dnext: u32,
    dprev: u32,
    snext: u32,
    sprev: u32,
    /// The route is on the settle stack (a move may be owed) and the next one on it. Not touched by a grant or a free: an entry the stack holds for a route that is
    /// free or no longer stale is dropped when it is popped.
    queued: bool,
    qnext: u32,
}

/// The routes of one domain (IOL5): the head of their list and how many (every state but free and leaked), and, once the domain's destruction is over
/// (`Vectors::domain_released`), the name of its object, to be told TERMINATED when the last route is given back (`Vectors::take_spent_term`, ODV1). The entries are
/// a pool of as many as there are routes (a domain that has routes has one at least), found by the domain's id in a hash table of the same size (`buckets`: each a
/// chain through `hnext`), both made at boot and never grown. A destroyed domain's routes may outlive its device slot's reuse (they wait for their harts to retire
/// them): the id, generation and all, tells the two domains apart.
#[derive(Clone, Copy)]
struct DomRoutes {
    /// The domain's id (the key); 0 for an entry of the free list.
    dom: u64,
    head: u32,
    count: u32,
    term: Option<[u64; 2]>,
    /// The next entry of the bucket's chain, or of the free list.
    hnext: u32,
}

const NO_DOM: DomRoutes = DomRoutes {
    dom: 0,
    head: NONE,
    count: 0,
    term: None,
    hnext: NONE,
};

// (by hand, not derived: the derived `fmt` builds arrays of every field's name and value, over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for VecRoute {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("VecRoute");
        debug_vecroute_0(self, &mut d);
        debug_vecroute_1(self, &mut d);
        d.finish()
    }
}

/// Fields of `VecRoute`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_vecroute_0(s: &VecRoute, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("gen", &s.gen);
    d.field("state", &s.state);
    d.field("obj", &s.obj);
    d.field("domain", &s.domain);
    d.field("index", &s.index);
    d.field("file", &s.file);
}

/// Fields of `VecRoute`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_vecroute_1(s: &VecRoute, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("job", &s.job);
    d.field("named", &s.named);
    d.field("target", &s.target);
    d.field("busy", &s.busy);
    d.field("placed", &s.placed);
    d.field("dnext", &s.dnext);
    d.field("snext", &s.snext);
}

impl VecRoute {
    /// A granting route: every field as `FREE`'s but the generation, set field by field (no second route's worth of stack for a literal).
    fn reset(&mut self, state: RState, domain: u64, index: u16, job: JobId) {
        self.state = state;
        self.obj = None;
        self.domain = domain;
        self.index = index;
        self.file = 0;
        self.job = job;
        self.named = None;
        self.target = None;
        self.busy = true;
        self.placed = true;
        self.dnext = NONE;
        self.dprev = NONE;
        self.snext = NONE;
        self.sprev = NONE;
    }
}

const FREE: VecRoute = VecRoute {
    gen: 0,
    state: RState::Free,
    obj: None,
    domain: 0,
    index: 0,
    file: 0,
    job: JobId::ROOT,
    named: None,
    target: None,
    busy: false,
    placed: true,
    dnext: NONE,
    dprev: NONE,
    snext: NONE,
    sprev: NONE,
    queued: false,
    qnext: NONE,
};

/// A step that cannot go on: try again later (`Busy`: another move is in flight; `NotReady`: an identity is not open yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveError {
    /// The object is dead (revoked, or its domain destroyed).
    Dead,
    /// The calling hart has no free identity.
    NoMemory,
    /// Another move of the vector is in flight, or an identity it moves to is not open yet: wait and try again.
    Busy,
}

/// What a move step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    /// Nothing to do: the vector is where it was asked to be (or the calling hart is leaving).
    Stays,
    /// A new identity is open here: rewrite the entry (`retarget_begin`), fence, `fenced`.
    Retarget,
}

/// What a lock-free reader of a vector route sees (ODV2): the route, the object that fires for it and the file to notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteView {
    pub v: VectorRef,
    pub obj: ObjId,
    pub file: u64,
}

/// The `place` word's codes (low 32 bits; the high 32 are the route's generation).
const PLACE_NONE: u64 = 0;
const PLACE_UNPLACED: u64 = 1;
/// Codes from this up are a request to move the route to file `code - PLACE_REQ`.
const PLACE_REQ: u64 = 2;
/// A request the worker took and is making (`take_request`): `interrupt_deliver_here` cancels it ([`RouteWords::mark_placed`]); the worker's end of it ([`RouteWords::finish_place`]) and its failure ([`RouteWords::unplace`]) find it cancelled and do nothing.
const PLACE_TAKEN: u64 = 1 << 30;

struct RWord {
    /// Even: stable; odd: the writer is storing (the head of the consistency read).
    seq: AtomicU64,
    /// The route's generation, plus one in bit 32 when it is live with an object.
    head: AtomicU64,
    obj_index: AtomicU64,
    obj_gen: AtomicU64,
    file: AtomicU64,
    /// Placement (8.5): `gen << 32 | code`, a word of its own so that a first wait or acknowledgement takes it with one compare-and-swap, no lock.
    place: AtomicU64,
    /// ODV4: where a grant's or a move's step waits (`gen << 32 | AIM_BUSY | AIM_VALID | hart << 11 | id`): the identity the route is waiting to see
    /// open and whether a move is in flight, for the waits that look with no lock before they take the route table's lock ([`RouteWords::aim_ready`]).
    aim: AtomicU64,
}

const AIM_BUSY: u64 = 1 << 31;
const AIM_VALID: u64 = 1 << 30;

/// The vector routes as words, for readers with no lock (ODV2): the interrupt path finds a route's object and file here, and a first wait or
/// acknowledgement claims the route's placement. Written only by [`Vectors`] (under the route table's lock), by a seqlock for the object and file.
pub struct RouteWords {
    w: alloc::boxed::Box<[RWord]>,
    /// Routes in the unplaced code now (one load for the wait path).
    unplaced: AtomicU64,
    /// Stray bits taken from files at acknowledgement (8.4).
    strays: AtomicU64,
    /// The routes whose placement is requested (`claim_place` sets, `next_request` takes): the device worker's queue of them (`aia::PLACE_PENDING`, ODV2).
    pending: PendingSet,
    /// Placements the device worker made, and ones it could not (the route asked again at its next first wait or acknowledgement): `debug_stat` 371 and 372.
    placed: AtomicU64,
    failed: AtomicU64,
    /// Readers of a route's file (a notice or an acknowledgement, between the read of the route's word and the end of its file operation): the destruction of a
    /// domain frees its files only when none is inside ([`RouteWords::quiet`]), so a reader that read the word before the route ended never writes a freed frame.
    readers: AtomicU64,
}

impl RouteWords {
    /// The words of `n` routes, all ended. `None` without memory.
    pub fn new(n: usize) -> Option<RouteWords> {
        let mut w = Vec::new();
        w.try_reserve_exact(n).ok()?;
        w.resize_with(n, || RWord {
            seq: AtomicU64::new(0),
            head: AtomicU64::new(0),
            obj_index: AtomicU64::new(0),
            obj_gen: AtomicU64::new(0),
            file: AtomicU64::new(0),
            place: AtomicU64::new(0),
            aim: AtomicU64::new(0),
        });
        Some(RouteWords {
            w: w.into_boxed_slice(),
            unplaced: AtomicU64::new(0),
            strays: AtomicU64::new(0),
            pending: PendingSet::new(n),
            placed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            readers: AtomicU64::new(0),
        })
    }

    /// The route `n` as it is now, if it is live with an object. No lock: the head is read, then the object and the file, then the head again; a write in
    /// between (an odd or a changed head) makes the reader read again (the writer's stores are four).
    /// A reader enters: until [`RouteWords::leave`], no domain's files are freed. Before the read of the route's word.
    pub fn enter(&self) {
        // (`fault-readers-uncounted`, the negative control of the vectors' concurrency model: readers not counted, so a destruction frees a file one is still writing)
        if cfg!(feature = "fault-readers-uncounted") {
            return;
        }
        self.readers.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// The reader's file operation is over.
    pub fn leave(&self) {
        if cfg!(feature = "fault-readers-uncounted") {
            return;
        }
        self.readers.fetch_sub(1, Ordering::SeqCst);
    }

    /// No reader is inside (the writer has cleared the route's word first: a reader that enters after sees no route). The destruction waits for it before it frees files.
    pub fn quiet(&self) -> bool {
        fence(Ordering::SeqCst);
        self.readers.load(Ordering::SeqCst) == 0
    }

    pub fn read(&self, n: u32) -> Option<RouteView> {
        let w = self.w.get(usize::try_from(n).ok()?)?;
        loop {
            let s1 = w.seq.load(Ordering::Acquire);
            if s1 & 1 == 0 {
                let head = w.head.load(Ordering::Relaxed);
                let (oi, og) = (
                    w.obj_index.load(Ordering::Relaxed),
                    w.obj_gen.load(Ordering::Relaxed),
                );
                let file = w.file.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if w.seq.load(Ordering::Relaxed) == s1 {
                    if head >> 32 == 0 {
                        return None;
                    }
                    return Some(RouteView {
                        v: VectorRef {
                            n,
                            gen: (head & 0xffff_ffff) as u32,
                        },
                        obj: ObjId::from_parts(u32::try_from(oi).ok()?, og),
                        file,
                    });
                }
            }
            crate::sync::spin_loop();
        }
    }

    /// Publish route `n`: live (its generation, object and file) or ended. A writer's call, under `AIA` (the writers are serialised); readers take no lock.
    pub fn write(&self, n: usize, live: Option<(u32, ObjId, u64)>) {
        let Some(w) = self.w.get(n) else { return };
        let s = w.seq.load(Ordering::Relaxed);
        w.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        match live {
            Some((gen, obj, file)) => {
                w.obj_index.store(u64::from(obj.index()), Ordering::Relaxed);
                w.obj_gen.store(obj.gen(), Ordering::Relaxed);
                w.file.store(file, Ordering::Relaxed);
                w.head.store(1 << 32 | u64::from(gen), Ordering::Relaxed);
            }
            None => w.head.store(0, Ordering::Relaxed),
        }
        w.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// The aim of route `v` (ODV4): `place` the identity its grant's or move's step waits to see open (`None`: keep the one there; `Some(None)`: none), and
    /// whether a move is in flight. A writer's call, under `AIA`.
    fn set_aim(&self, v: VectorRef, place: Option<Option<Place>>, busy: bool) {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return;
        };
        let old = w.aim.load(Ordering::Relaxed);
        let keep = if old >> 32 == u64::from(v.gen) {
            old & (AIM_VALID | 0x3fff_ffff)
        } else {
            0
        };
        let bits = match place {
            None => keep,
            Some(None) => 0,
            Some(Some(p)) if p.id < 1 << 11 => {
                AIM_VALID | u64::from(p.hart) << 11 | u64::from(p.id)
            }
            Some(Some(_)) => 0,
        };
        w.aim.store(
            u64::from(v.gen) << 32 | bits | if busy { AIM_BUSY } else { 0 },
            Ordering::Release,
        );
    }

    /// Route `v`'s aim cleared (it ended or leaked): a wait that looks finds nothing to wait for and takes the lock, which answers.
    fn clear_aim(&self, v: VectorRef) {
        if let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) {
            w.aim.store(0, Ordering::Release);
        }
    }

    /// May a grant's or a move's step of route `v` go on (ODV4: the waits of `ksys::iodomain::wait_until` look here, with **no lock**, before they take the
    /// route table's)? False only when the look shows the step cannot: the identity the route waits for is still Opening (its word, `ids`), or, with `idle`,
    /// another move of the route is in flight. A word of another generation, or no aim, says nothing: the locked step answers (and publishes what it waits
    /// for, so the next look is lock-free).
    pub fn aim_ready(&self, ids: &crate::msiid::IdWords, v: VectorRef, idle: bool) -> bool {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return true;
        };
        let a = w.aim.load(Ordering::Acquire);
        if a >> 32 != u64::from(v.gen) {
            return true;
        }
        if idle && a & AIM_BUSY != 0 {
            return false;
        }
        if a & AIM_VALID != 0 {
            let p = Place {
                hart: ((a >> 11) & 0xffff) as u16,
                id: (a & 0x7ff) as u16,
            };
            // (only this route's own identity holds the step off: a place another route took since is no answer)
            if matches!(ids.slot(p), Some(Slot::Opening { route: Route::Vector(n), .. }) if n == v.n)
            {
                return false;
            }
        }
        true
    }

    /// Is a move of route `v` in flight (no lock)? The wait that asks sleeps for it rather than spin (`ksys::iodomain`).
    pub fn moving(&self, v: VectorRef) -> bool {
        usize::try_from(v.n)
            .ok()
            .and_then(|n| self.w.get(n))
            .is_some_and(|w| {
                let a = w.aim.load(Ordering::Acquire);
                a >> 32 == u64::from(v.gen) && a & AIM_BUSY != 0
            })
    }

    /// [`RouteWords::write`] with an object of no name (the models' routes have none): live with generation `gen` and file `file`, or ended.
    #[doc(hidden)]
    pub fn write_for_models(&self, n: usize, live: Option<(u32, u64)>) {
        self.write(
            n,
            live.map(|(gen, file)| (gen, ObjId::from_parts(1, 1), file)),
        );
    }

    /// Is route `v`'s placement unclaimed (the state the count of [`RouteWords::unplaced`] counts)?
    pub fn is_unplaced(&self, v: VectorRef) -> bool {
        usize::try_from(v.n)
            .ok()
            .and_then(|n| self.w.get(n))
            .is_some_and(|w| {
                w.place.load(Ordering::Acquire) == u64::from(v.gen) << 32 | PLACE_UNPLACED
            })
    }

    /// Routes attached and not yet claimed by a first wait or acknowledgement.
    pub fn unplaced(&self) -> u64 {
        self.unplaced.load(Ordering::Acquire)
    }

    /// The first `object_wait` or `interrupt_ack` of route `v`'s object (8.5): claims the placement for file `to`, once, with one compare-and-swap.
    /// True the first time only (the caller posts the route to the worker, [`RouteWords::take_request`]).
    pub fn claim_place(&self, v: VectorRef, to: u16) -> bool {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return false;
        };
        let from = u64::from(v.gen) << 32 | PLACE_UNPLACED;
        let req = u64::from(v.gen) << 32 | (PLACE_REQ.wrapping_add(u64::from(to)));
        if w.place
            .compare_exchange(from, req, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // (`fault-claim-no-count`, the negative control of `route_place_concurrency`: the count of unplaced routes is left where it was)
            if !cfg!(feature = "fault-claim-no-count") {
                self.unplaced.fetch_sub(1, Ordering::AcqRel);
            }
            self.pending.set(usize::try_from(v.n).unwrap_or(usize::MAX));
            true
        } else {
            false
        }
    }

    /// `interrupt_deliver_here` places the vector itself: the route is marked placed (no first wait or acknowledgement asks for a placement), and a request an earlier
    /// first wait or acknowledgement made, or that the worker took and has not begun, is cancelled (the explicit call is the later word).
    /// True when it cancelled something (the route was unplaced, or a placement was asked or taken): then a call that fails to place the route
    /// gives that back with [`RouteWords::restore_unplaced`].
    pub fn mark_placed(&self, v: VectorRef) -> bool {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return false;
        };
        let gen = u64::from(v.gen) << 32;
        loop {
            let cur = w.place.load(Ordering::Acquire);
            if cur >> 32 != u64::from(v.gen) || cur & 0xffff_ffff == PLACE_NONE {
                return false;
            }
            if w.place
                .compare_exchange(cur, gen | PLACE_NONE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                if cur & 0xffff_ffff == PLACE_UNPLACED {
                    self.unplaced.fetch_sub(1, Ordering::AcqRel);
                }
                return true;
            }
        }
    }

    /// The explicit placement that [`RouteWords::mark_placed`] cancelled the route's pending one for did not happen (no free identity here, a move busy past its
    /// bound): the route is unplaced again, so the next first wait or acknowledgement asks (nothing changed, as SYSCALLS says). Nothing if the word moved on.
    pub fn restore_unplaced(&self, v: VectorRef) {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return;
        };
        let none = u64::from(v.gen) << 32 | PLACE_NONE;
        let again = u64::from(v.gen) << 32 | PLACE_UNPLACED;
        let live = w.head.load(Ordering::Acquire) >> 32 != 0;
        if live
            && w.place
                .compare_exchange(none, again, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.unplaced.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Is the placement the worker took for `v` still its to make (not cancelled by `interrupt_deliver_here`)?
    pub fn still_taken(&self, v: VectorRef) -> bool {
        usize::try_from(v.n)
            .ok()
            .and_then(|n| self.w.get(n))
            .is_some_and(|w| {
                w.place.load(Ordering::Acquire) == u64::from(v.gen) << 32 | PLACE_TAKEN
            })
    }

    /// The worker made the placement it took: the route is placed. False if it was cancelled (an `interrupt_deliver_here` came since) or the route ended.
    pub fn finish_place(&self, v: VectorRef) -> bool {
        let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) else {
            return false;
        };
        let g = u64::from(v.gen) << 32;
        w.place
            .compare_exchange(
                g | PLACE_TAKEN,
                g | PLACE_NONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// The next route whose placement was requested, and the file it was asked for (the worker's step): the request is taken.
    pub fn next_request(&self) -> Option<(VectorRef, u16)> {
        loop {
            let n = self.pending.take_from(0)?;
            if let Some(r) = self.take_request(u32::try_from(n).ok()?) {
                return Some(r);
            }
        }
    }

    /// Count a placement the worker made.
    pub fn count_placed(&self) {
        self.placed.fetch_add(1, Ordering::Relaxed);
    }

    /// Placements made by the worker, and failed ones.
    pub fn placements(&self) -> (u64, u64) {
        (
            self.placed.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
        )
    }

    /// Is any placement requested?
    pub fn requested(&self) -> bool {
        self.pending.any()
    }

    /// The placement requested for route `n` (the worker's step): the route and the file, the request taken (the word is none). `None`: nothing requested.
    pub fn take_request(&self, n: u32) -> Option<(VectorRef, u16)> {
        let w = self.w.get(usize::try_from(n).ok()?)?;
        loop {
            let cur = w.place.load(Ordering::Acquire);
            let code = cur & 0xffff_ffff;
            if !(PLACE_REQ..PLACE_TAKEN).contains(&code) {
                return None;
            }
            let taken = cur & !0xffff_ffff | PLACE_TAKEN;
            if w.place
                .compare_exchange(cur, taken, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some((
                    VectorRef {
                        n,
                        gen: (cur >> 32) as u32,
                    },
                    u16::try_from(code.checked_sub(PLACE_REQ)?).ok()?,
                ));
            }
        }
    }

    /// A placement the worker could not make (no free identity on the file, a move that stayed busy past its bound, a fence that timed out): the route is unplaced
    /// again, so that the next first wait or acknowledgement asks once more (owner answer 4). Nothing if the route ended or was placed meanwhile.
    pub fn unplace(&self, v: VectorRef) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) {
            let none = u64::from(v.gen) << 32 | PLACE_TAKEN;
            let again = u64::from(v.gen) << 32 | PLACE_UNPLACED;
            let live = w.head.load(Ordering::Acquire) >> 32 != 0;
            if live
                && w.place
                    .compare_exchange(none, again, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.unplaced.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    /// Route `v` is attached: its placement is not claimed yet (a writer's call, under `AIA`).
    pub fn set_unplaced(&self, v: VectorRef) {
        if let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) {
            w.place
                .store(u64::from(v.gen) << 32 | PLACE_UNPLACED, Ordering::Release);
            self.unplaced.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Route `v` is placed for good (an ended route): an unclaimed placement is dropped.
    pub fn clear_place(&self, v: VectorRef) {
        if let Some(w) = usize::try_from(v.n).ok().and_then(|n| self.w.get(n)) {
            let cur = w.place.load(Ordering::Acquire);
            let none = u64::from(v.gen) << 32 | PLACE_NONE;
            if cur >> 32 == u64::from(v.gen)
                && cur & 0xffff_ffff == PLACE_UNPLACED
                && w.place
                    .compare_exchange(cur, none, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.unplaced.fetch_sub(1, Ordering::AcqRel);
            } else if cur >> 32 == u64::from(v.gen) {
                let _ = w
                    .place
                    .compare_exchange(cur, none, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }
}

/// A message on identity `p` (the interrupt path, ODV2: no `AIA`, no `OBJ0`; `ids` and `rw` are the words the writers keep, `v` a view of the objects): if `p`
/// is a vector's (live, moved away from, or retiring after a move), the notice of 8.5 on the vector's file, in **one take of the object's lock**. Whether an
/// object was signalled. `None`: not a vector's identity.
pub fn notice_in<M: PhysMem64>(
    rw: &RouteWords,
    ids: &crate::msiid::IdWords,
    v: &mut crate::observe::View<'_, crate::ipc::KObj>,
    mem: &M,
    p: Place,
) -> Option<bool> {
    let n = vector_n(ids.slot(p)?)?;
    rw.enter();
    let out = match rw.read(n) {
        // (granting: the arm takes the bit; revoking or dead: nobody's)
        None => false,
        Some(r) => ipc::interrupt_vector_notice(v, r.obj, r.v, || {
            let took = file_notice(mem, r.file);
            off_if_gone(rw, mem, &r);
            took
        }),
    };
    rw.leave();
    Some(out)
}

/// A route that ended while a reader was inside its file operation (a leak: IO8): the file is switched off again by the reader, after its own operation, so the
/// operation cannot leave it armed. The leak publishes the route's end before it disables the file, so one of the two comes last. In the object's section: the
/// object outlives the file's frame on a revoke, and `RouteWords::quiet` holds a destruction's frees back.
fn off_if_gone<M: PhysMem64>(rw: &RouteWords, mem: &M, r: &RouteView) {
    // (`fault-leak-no-recheck`, a negative control: the reader leaves the file as its operation left it, armed, on a leaked vector)
    if cfg!(feature = "fault-leak-no-recheck") {
        return;
    }
    if rw.read(r.v.n).is_none_or(|x| x.v != r.v) {
        if let Ok(f) = Mrif::new(r.file) {
            let _ = f.disable(mem, VECTOR_DATA);
        }
    }
}

/// The route a slot of a vector's identity names (live, moved away from, or retiring after a move).
pub fn vector_n(s: Slot) -> Option<u32> {
    match s {
        Slot::Live {
            route: Route::Vector(n),
            ..
        }
        | Slot::Moved {
            route: Route::Vector(n),
            ..
        }
        | Slot::Retiring {
            route: Route::Vector(n),
            moved: true,
        } => Some(n),
        _ => None,
    }
}

/// `interrupt_ack` on vector object `obj` (route `vr`, its words in `rw`): BAD_STATE for a dead vector or one that has not fired; else INTERRUPT is cleared, the
/// file's stray bits are taken and counted (8.4), the file is armed again, and a message that came while it was masked fires it again at once: all in one take
/// of the object's lock (ODV2). The claims so far.
pub fn ack_in<M: PhysMem64>(
    rw: &RouteWords,
    v: &mut crate::observe::View<'_, crate::ipc::KObj>,
    mem: &M,
    obj: ObjId,
    vr: VectorRef,
) -> Result<u64, abi::status::Status> {
    use abi::status::Status;
    rw.enter();
    let out = match rw.read(vr.n).filter(|r| r.v == vr && r.obj == obj) {
        None => Err(Status::BadState),
        Some(r) => ipc::interrupt_vector_ack(v, obj, vr, || {
            rw.strays
                .fetch_add(file_strays(mem, r.file), Ordering::AcqRel);
            let again = ack_arm(mem, r.file);
            off_if_gone(rw, mem, &r);
            again
        }),
    };
    rw.leave();
    out
}

/// A vector's whole `interrupt_ack` (ODV2): [`ack_in`], then, the first time, the request that the vector be placed on file `here` (one compare-and-swap, no lock; the device
/// worker makes the placement: [`RouteWords::next_request`]). The claims so far, and whether a placement was requested (the caller then queues the worker's unit).
pub fn ack_call<M: PhysMem64>(
    rw: &RouteWords,
    v: &mut crate::observe::View<'_, crate::ipc::KObj>,
    mem: &M,
    obj: ObjId,
    vr: VectorRef,
    here: Option<u16>,
) -> Result<(u64, bool), abi::status::Status> {
    let claims = ack_in(rw, v, mem, obj, vr)?;
    Ok((claims, here.is_some_and(|f| rw.claim_place(vr, f))))
}

/// How [`Vectors::attach`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attached {
    /// The route names the object and the file is armed.
    Done,
    /// The route is not live (state or generation): nothing changed.
    Refused,
    /// The route is live and the object is gone: nothing changed (the caller revokes the route as an orphan).
    ObjectGone,
}

/// The vector routes (`Route::Vector(n)` is slot `n`), sized at boot.
pub struct Vectors {
    routes: Vec<VecRoute>,
    /// The free routes, a queue (a freed route goes to the tail, so reuse stays delayed as next-fit made it): head and tail.
    free_head: u32,
    free_tail: u32,
    /// The revoking routes, a doubly linked list through `snext` and `sprev`: head and tail.
    rev_head: u32,
    rev_tail: u32,
    /// The spent routes, a stack through `snext`.
    spent_head: u32,
    /// The routes that may owe a move (the settle stack, through `qnext`; one entry a route): what a hart's evacuation, a fence that named a moved-away identity and
    /// a given-up move push. `next_to_settle` pops it, so a settle never reads the table.
    settle_head: u32,
    /// The routes in each state (`state_ix`): the counts the gauges read.
    in_state: [u64; STATES],
    /// The routes of each domain that has any (`DomRoutes`): the pool of entries, the first of the free ones, and the hash table that finds an entry by its domain's id.
    doms: Vec<DomRoutes>,
    dom_free: u32,
    buckets: Vec<u32>,
    /// Stray bits taken from files at acknowledgement (8.4; the store counts the ones it finds at revoke and release).
    /// Routes not free (granting, live, revoking, dead, spent or leaked).
    used: u64,
    leaked: u64,
    /// The routes as words for readers with no lock (ODV2): the object and the file of a live route, and its placement.
    words: Arc<RouteWords>,
    spent: u64,
    /// A fence completed naming an identity its route had already moved away from (a hart went offline during a grant or a move):
    /// the caller runs the settle of the moves (`take_resettle`).
    resettle: bool,
    /// Routes whose give-back is owed: ended (revoking or dead) or spent, up to the call to [`Vectors::credited`] that follows the credit of the charge. The same count as
    /// `settling` until a spent route's charge is credited, kept in an atomic a caller reads with no lock (`owed_gauge`): the device-domain create looks at it on a
    /// refusal for quota or memory, and takes no lock of the interrupt table's for that (SCHED-SMP-SPEC (g)). Written under the table's lock, with the state it counts.
    owed: Arc<AtomicU64>,
}

/// The number of route states.
const STATES: usize = 7;

fn state_ix(s: RState) -> usize {
    match s {
        RState::Free => 0,
        RState::Granting => 1,
        RState::Live => 2,
        RState::Revoking => 3,
        RState::Dead => 4,
        RState::Spent => 5,
        RState::Leaked => 6,
    }
}

/// The file protocol of a notice (8.5) on an armed vector: whether the object fires. Atomic operations only, no lock.
pub fn file_notice<M: PhysMem64>(mem: &M, file: u64) -> bool {
    let Ok(f) = Mrif::new(file) else {
        return false;
    };
    let _ = f.disable(mem, VECTOR_DATA);
    if f.take_pending(mem, VECTOR_DATA).unwrap_or(false) {
        return true;
    }
    // another path took the bit: armed again, and a bit that came in between is taken now
    let _ = f.enable(mem, VECTOR_DATA);
    if f.take_pending(mem, VECTOR_DATA).unwrap_or(false) {
        let _ = f.disable(mem, VECTOR_DATA);
        return true;
    }
    false
}

/// Arm a vector's file (8.5, an acknowledgement or the grant's end): set the enable bit, then take the pending bit; if it was set,
/// clear the enable bit again: the object fires at once from software.
pub fn file_arm<M: PhysMem64>(mem: &M, file: u64) -> bool {
    let Ok(f) = Mrif::new(file) else {
        return false;
    };
    let _ = f.enable(mem, VECTOR_DATA);
    if f.take_pending(mem, VECTOR_DATA).unwrap_or(false) {
        let _ = f.disable(mem, VECTOR_DATA);
        return true;
    }
    false
}

/// The acknowledgement's half of D5 for a vector: `file_arm`. The negative-control builds break it (IOMMU9): `fault-vector-no-unmask`
/// leaves the identity disabled (nothing is delivered after the first), `fault-vector-no-repend` enables it but drops the message
/// that came while it was masked.
pub fn ack_arm<M: PhysMem64>(mem: &M, file: u64) -> bool {
    if cfg!(feature = "fault-vector-no-unmask") {
        return false;
    }
    if cfg!(feature = "fault-vector-no-repend") {
        if let Ok(f) = Mrif::new(file) {
            let _ = f.enable(mem, VECTOR_DATA);
        }
        return false;
    }
    file_arm(mem, file)
}

/// Take and count the stray bits of a file (8.4): pending bits of identities other than the granted one.
pub fn file_strays<M: PhysMem64>(mem: &M, file: u64) -> u64 {
    Mrif::new(file)
        .ok()
        .and_then(|f| f.stray(mem, VECTOR_DATA).ok())
        .map_or(0, |w| w.iter().map(|x| u64::from(x.count_ones())).sum())
}

impl Vectors {
    /// `n` routes (the kernel: twice the identities of every file, so that routes whose charge is not given back yet never starve a
    /// grant). `None` without memory.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the route table is made once, at boot)
    pub fn new(n: usize) -> Option<Vectors> {
        let mut routes = Vec::new();
        routes.try_reserve_exact(n).ok()?;
        routes.resize(n, FREE);
        // (the free queue: every route, in order)
        for (k, r) in routes.iter_mut().enumerate() {
            r.snext = u32::try_from(k.checked_add(1)?)
                .ok()
                .filter(|_| k.saturating_add(1) < n)
                .unwrap_or(NONE);
        }
        let mut doms = Vec::new();
        doms.try_reserve_exact(n).ok()?;
        doms.resize(n, NO_DOM);
        for (k, d) in doms.iter_mut().enumerate() {
            d.hnext = u32::try_from(k.checked_add(1)?)
                .ok()
                .filter(|_| k.saturating_add(1) < n)
                .unwrap_or(NONE);
        }
        let mut buckets = Vec::new();
        let size = n.max(1).checked_next_power_of_two()?;
        buckets.try_reserve_exact(size).ok()?;
        buckets.resize(size, NONE);
        let mut in_state = [0u64; STATES];
        in_state[0] = n as u64;
        let words = Arc::new(RouteWords::new(n)?);
        Some(Vectors {
            free_head: if n == 0 { NONE } else { 0 },
            free_tail: u32::try_from(n.saturating_sub(1))
                .ok()
                .filter(|_| n > 0)
                .unwrap_or(NONE),
            rev_head: NONE,
            rev_tail: NONE,
            spent_head: NONE,
            settle_head: NONE,
            in_state,
            doms,
            dom_free: if n == 0 { NONE } else { 0 },
            buckets,
            routes,
            used: 0,
            leaked: 0,
            words,
            spent: 0,
            resettle: false,
            owed: Arc::new(AtomicU64::new(0)),
        })
    }

    fn at(&self, v: VectorRef) -> Option<&VecRoute> {
        self.routes
            .get(usize::try_from(v.n).ok()?)
            .filter(|r| r.gen == v.gen && r.state != RState::Free)
    }

    fn at_mut(&mut self, v: VectorRef) -> Option<&mut VecRoute> {
        self.routes
            .get_mut(usize::try_from(v.n).ok()?)
            .filter(|r| r.gen == v.gen && r.state != RState::Free)
    }

    fn by_n(&self, n: u32) -> Option<VectorRef> {
        let r = self.routes.get(usize::try_from(n).ok()?)?;
        (r.state != RState::Free).then_some(VectorRef { n, gen: r.gen })
    }

    // ---- the indexes (IOL5) -----------------------------------------------------------------------------------------------

    /// Route `k` is in state `to`: the one place a route's state changes (but a freed route, which `take_spent_term` makes), with the counts and the list of the
    /// state (the revoking list, the spent stack), and the domain's list (a route that leaks leaves it).
    fn set_state(&mut self, k: usize, to: RState) {
        let Some(from) = self.routes.get(k).map(|r| r.state) else {
            return;
        };
        if from == to {
            return;
        }
        if from == RState::Revoking {
            self.rev_unlink(k);
        }
        if to == RState::Revoking {
            self.rev_push(k);
        }
        if to == RState::Spent {
            let head = self.spent_head;
            if let Some(r) = self.routes.get_mut(k) {
                r.snext = head;
            }
            self.spent_head = u32::try_from(k).unwrap_or(NONE);
        }
        if matches!(to, RState::Leaked) && !matches!(from, RState::Free | RState::Leaked) {
            self.dom_unlink(k);
        }
        if let Some(c) = self.in_state.get_mut(state_ix(from)) {
            *c = c.saturating_sub(1);
        }
        if let Some(c) = self.in_state.get_mut(state_ix(to)) {
            *c = c.saturating_add(1);
        }
        if let Some(r) = self.routes.get_mut(k) {
            r.state = to;
        }
    }

    /// Route `k` goes at the tail of the revoking list.
    fn rev_push(&mut self, k: usize) {
        let kk = u32::try_from(k).unwrap_or(NONE);
        let tail = self.rev_tail;
        if let Some(r) = self.routes.get_mut(k) {
            r.snext = NONE;
            r.sprev = tail;
        }
        match self.routes.get_mut(tail as usize) {
            Some(t) if tail != NONE => t.snext = kk,
            _ => self.rev_head = kk,
        }
        self.rev_tail = kk;
    }

    /// Route `k` leaves the revoking list.
    fn rev_unlink(&mut self, k: usize) {
        let Some((prev, next)) = self.routes.get(k).map(|r| (r.sprev, r.snext)) else {
            return;
        };
        match self.routes.get_mut(prev as usize) {
            Some(p) if prev != NONE => p.snext = next,
            _ => self.rev_head = next,
        }
        match self.routes.get_mut(next as usize) {
            Some(n) if next != NONE => n.sprev = prev,
            _ => self.rev_tail = prev,
        }
        if let Some(r) = self.routes.get_mut(k) {
            r.snext = NONE;
            r.sprev = NONE;
        }
    }

    /// Route `k` goes at the tail of the free queue.
    fn free_push(&mut self, k: usize) {
        let kk = u32::try_from(k).unwrap_or(NONE);
        if let Some(r) = self.routes.get_mut(k) {
            r.snext = NONE;
        }
        let tail = self.free_tail;
        match self.routes.get_mut(tail as usize) {
            Some(t) if tail != NONE => t.snext = kk,
            _ => self.free_head = kk,
        }
        self.free_tail = kk;
    }

    /// The bucket of domain `raw`'s id.
    fn dom_bucket(&self, raw: u64) -> usize {
        let h = raw.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
        usize::try_from(h).unwrap_or(0) & self.buckets.len().saturating_sub(1)
    }

    /// The entry of domain `raw` in the pool, if it has one.
    fn dom_ix(&self, raw: u64) -> Option<usize> {
        let mut cur = *self.buckets.get(self.dom_bucket(raw))?;
        while cur != NONE {
            let e = self.doms.get(cur as usize)?;
            step();
            if e.dom == raw {
                return Some(cur as usize);
            }
            cur = e.hnext;
        }
        None
    }

    /// The entry of domain `raw`, if the domain has routes.
    fn dom_entry(&self, raw: u64) -> Option<(usize, DomRoutes)> {
        let ix = self.dom_ix(raw)?;
        let e = *self.doms.get(ix)?;
        (e.count > 0).then_some((ix, e))
    }

    /// The entry of domain `raw` for a new route: its own, or a free one taken for it (none left is not possible while a route is free: an entry is a domain with a
    /// route, and there are as many entries as routes).
    fn dom_claim(&mut self, raw: u64) -> Option<usize> {
        if let Some(ix) = self.dom_ix(raw) {
            return Some(ix);
        }
        let ix = usize::try_from(self.dom_free)
            .ok()
            .filter(|_| self.dom_free != NONE)?;
        let b = self.dom_bucket(raw);
        let chain = *self.buckets.get(b)?;
        let e = self.doms.get_mut(ix)?;
        self.dom_free = e.hnext;
        *e = DomRoutes {
            dom: raw,
            hnext: chain,
            ..NO_DOM
        };
        *self.buckets.get_mut(b)? = u32::try_from(ix).ok()?;
        Some(ix)
    }

    /// Entry `ix` goes back to the free list if it has no route (a claim whose grant did not go on).
    fn dom_drop_if_empty(&mut self, ix: usize) {
        let Some(e) = self
            .doms
            .get(ix)
            .copied()
            .filter(|e| e.count == 0 && e.dom != 0)
        else {
            return;
        };
        let b = self.dom_bucket(e.dom);
        let me = u32::try_from(ix).unwrap_or(NONE);
        let mut cur = self.buckets.get(b).copied().unwrap_or(NONE);
        let mut prev = NONE;
        while cur != NONE && cur != me {
            prev = cur;
            cur = self.doms.get(cur as usize).map_or(NONE, |x| x.hnext);
        }
        if cur != me {
            return;
        }
        if prev == NONE {
            if let Some(slot) = self.buckets.get_mut(b) {
                *slot = e.hnext;
            }
        } else if let Some(p) = self.doms.get_mut(prev as usize) {
            p.hnext = e.hnext;
        }
        if let Some(x) = self.doms.get_mut(ix) {
            *x = DomRoutes {
                hnext: self.dom_free,
                ..NO_DOM
            };
        }
        self.dom_free = me;
    }

    /// Route `k` joins the list of entry `ix` (at its head).
    fn dom_link(&mut self, ix: usize, k: usize) {
        let kk = u32::try_from(k).unwrap_or(NONE);
        let Some(e) = self.doms.get_mut(ix) else {
            return;
        };
        let old = e.head;
        e.head = kk;
        e.count = e.count.saturating_add(1);
        if let Some(r) = self.routes.get_mut(k) {
            r.dprev = NONE;
            r.dnext = old;
        }
        if let Some(o) = self.routes.get_mut(old as usize).filter(|_| old != NONE) {
            o.dprev = kk;
        }
    }

    /// Route `k` leaves its domain's list (it was freed or leaked). The entry's name for the domain's object goes with its last route.
    fn dom_unlink(&mut self, k: usize) {
        let Some((raw, prev, next)) = self.routes.get(k).map(|r| (r.domain, r.dprev, r.dnext))
        else {
            return;
        };
        let Some(ix) = self.dom_ix(raw) else { return };
        match self.routes.get_mut(prev as usize) {
            Some(p) if prev != NONE => p.dnext = next,
            _ => {
                if let Some(e) = self.doms.get_mut(ix) {
                    e.head = next;
                }
            }
        }
        if let Some(n) = self.routes.get_mut(next as usize).filter(|_| next != NONE) {
            n.dprev = prev;
        }
        if let Some(r) = self.routes.get_mut(k) {
            r.dnext = NONE;
            r.dprev = NONE;
        }
        if let Some(e) = self.doms.get_mut(ix) {
            e.count = e.count.saturating_sub(1);
        }
        // (the entry goes with its last route, and its name for the domain's object with it)
        self.dom_drop_if_empty(ix);
    }

    /// The indexes against a full scan (IOL5; the models call it after every operation): the counts of the states, the free queue, the spent stack, the revoking list and
    /// every domain's list are exactly what the table's routes say. `Err` says what differs.
    #[cfg(feature = "count-visits")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a host test's oracle, `count-visits`)
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: a host test's oracle (`count-visits`, never built into the kernel): a full scan, whose panic is the test failing
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        use alloc::collections::BTreeSet;
        use alloc::format;
        let mut counts = [0u64; STATES];
        let (mut free, mut spent, mut revoking) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut listed_routes = 0u64;
        for (k, r) in self.routes.iter().enumerate() {
            counts[state_ix(r.state)] += 1;
            match r.state {
                RState::Free => {
                    free.insert(k as u32);
                }
                RState::Spent => {
                    spent.insert(k as u32);
                }
                RState::Revoking => {
                    revoking.insert(k as u32);
                }
                _ => {}
            }
            if !matches!(r.state, RState::Free | RState::Leaked) {
                listed_routes += 1;
            }
        }
        if counts != self.in_state {
            return Err(format!("state counts {:?}, scan {counts:?}", self.in_state));
        }
        // the free queue, in order
        let mut seen = BTreeSet::new();
        let (mut cur, mut last) = (self.free_head, NONE);
        while cur != NONE {
            if !seen.insert(cur) || self.routes[cur as usize].state != RState::Free {
                return Err(format!("free queue: route {cur} twice or not free"));
            }
            last = cur;
            cur = self.routes[cur as usize].snext;
        }
        if seen != free || last != self.free_tail {
            return Err(format!(
                "free queue {} routes, scan {}; tail {last} / {}",
                seen.len(),
                free.len(),
                self.free_tail
            ));
        }
        // the settle stack: one entry a queued route, and every queued route on it
        let mut seen = BTreeSet::new();
        let mut cur = self.settle_head;
        while cur != NONE {
            let r = &self.routes[cur as usize];
            if !seen.insert(cur) || !r.queued {
                return Err(format!("settle stack: route {cur} twice or not queued"));
            }
            cur = r.qnext;
        }
        let flagged = self.routes.iter().filter(|r| r.queued).count();
        if flagged != seen.len() {
            return Err(format!(
                "settle stack {} routes, {flagged} flagged",
                seen.len()
            ));
        }
        // the spent stack
        let mut seen = BTreeSet::new();
        let mut cur = self.spent_head;
        while cur != NONE {
            if !seen.insert(cur) || self.routes[cur as usize].state != RState::Spent {
                return Err(format!("spent stack: route {cur} twice or not spent"));
            }
            cur = self.routes[cur as usize].snext;
        }
        if seen != spent {
            return Err(format!(
                "spent stack {} routes, scan {}",
                seen.len(),
                spent.len()
            ));
        }
        // the revoking list, both ways
        let mut seen = BTreeSet::new();
        let (mut cur, mut prev) = (self.rev_head, NONE);
        while cur != NONE {
            let r = &self.routes[cur as usize];
            if !seen.insert(cur) || r.state != RState::Revoking || r.sprev != prev {
                return Err(format!(
                    "revoking list: route {cur} twice, not revoking or badly linked back"
                ));
            }
            prev = cur;
            cur = r.snext;
        }
        if seen != revoking || prev != self.rev_tail {
            return Err(format!(
                "revoking list {} routes, scan {}",
                seen.len(),
                revoking.len()
            ));
        }
        // every domain's list: its routes, and every route that is not free or leaked on exactly one
        let mut on_lists = 0u64;
        let mut entries = 0usize;
        for (ix, e) in self.doms.iter().enumerate() {
            if e.dom == 0 {
                continue;
            }
            entries += 1;
            if self.dom_ix(e.dom) != Some(ix) {
                return Err(format!("domain entry {ix}: not found by its domain's id"));
            }
            let (mut cur, mut prev, mut n) = (e.head, NONE, 0u32);
            while cur != NONE {
                let r = &self.routes[cur as usize];
                if r.dprev != prev
                    || matches!(r.state, RState::Free | RState::Leaked)
                    || r.domain != e.dom
                {
                    return Err(format!("domain list {ix}: route {cur} badly linked, free or leaked, or another domain's"));
                }
                prev = cur;
                cur = r.dnext;
                n += 1;
                if n as usize > self.routes.len() {
                    return Err(format!("domain list {ix}: a list that does not end"));
                }
            }
            if n != e.count {
                return Err(format!("domain list {ix}: {n} routes, count {}", e.count));
            }
            if e.count == 0 {
                return Err(format!("domain list {ix}: an entry with no routes"));
            }
            on_lists += u64::from(n);
        }
        let mut free = 0usize;
        let mut cur = self.dom_free;
        while cur != NONE && free <= self.doms.len() {
            free += 1;
            cur = self.doms[cur as usize].hnext;
        }
        if entries + free != self.doms.len() {
            return Err(format!(
                "{entries} domain entries and {free} free ones, of {}",
                self.doms.len()
            ));
        }
        if on_lists != listed_routes {
            return Err(format!(
                "domain lists hold {on_lists} routes, scan {listed_routes}"
            ));
        }
        Ok(())
    }

    /// The state of route `v` (`None`: free, or a stale generation).
    pub fn state(&self, v: VectorRef) -> Option<RState> {
        self.at(v).map(|r| r.state)
    }

    /// The domain and index of route `v`.
    pub fn vector_of(&self, v: VectorRef) -> Option<(DomainId, u16)> {
        self.at(v).map(|r| (DomainId::from_raw(r.domain), r.index))
    }

    /// The identity the entry of route `v` names (fenced), and the one the route is on now (Opening while a move is not yet open).
    pub fn named(&self, v: VectorRef) -> Option<Place> {
        self.at(v)?.named
    }

    /// The identity route `v` is on now, and whether it is open (false: a move or a grant whose hart has not opened it yet).
    pub fn current(&self, ids: &MsiIds, v: VectorRef) -> Option<(Place, bool)> {
        self.at(v)?;
        current(ids, v.n)
    }

    /// Routes whose give-back is under way: revoking (the fence), dead (the harts' retires) or spent (the charge): what the device worker has yet to finish.
    pub fn settling(&self) -> u64 {
        self.count_in(&[RState::Revoking, RState::Dead, RState::Spent])
    }

    /// The routes in the given states (the counts kept with the states).
    fn count_in(&self, states: &[RState]) -> u64 {
        states
            .iter()
            .map(|&s| self.in_state.get(state_ix(s)).copied().unwrap_or(0))
            .sum()
    }

    /// The count of routes whose give-back is owed (see the field), to be read with no lock.
    pub fn owed_gauge(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.owed)
    }

    /// The charge of a route [`Vectors::take_spent_term`] returned is credited: it is no longer owed. Called after the credit, in the same section as the take.
    pub fn credited(&mut self) {
        self.owed.fetch_sub(1, Ordering::SeqCst);
    }

    /// Routes in use, live vectors, leaked ones, stray bits counted at acknowledgement, vectors not yet placed, routes spent.
    pub fn counts(&self) -> VecCounts {
        let live = self.count_in(&[
            RState::Granting,
            RState::Live,
            RState::Revoking,
            RState::Dead,
        ]);
        let dead = self.count_in(&[RState::Dead]);
        VecCounts {
            used: self.used,
            live,
            dead,
            leaked: self.leaked,
            strays: self.words.strays.load(Ordering::Acquire),
            unplaced: self.words.unplaced(),
            spent: self.spent,
        }
    }

    /// The vectors not yet placed by a first wait or acknowledgement (one load for the wait path).
    pub fn unplaced(&self) -> u64 {
        self.words.unplaced()
    }

    /// The routes' words, shared with the readers (ODV2): kept by the kernel for good, read with no lock.
    pub fn words(&self) -> Arc<RouteWords> {
        Arc::clone(&self.words)
    }

    /// Store route `n`'s word from its state: live with an object, or not.
    fn publish(&self, n: usize) {
        let live = self.routes.get(n).and_then(|r| match (r.state, r.obj) {
            (RState::Live, Some(o)) => Some((r.gen, o, r.file)),
            _ => None,
        });
        self.words.write(n, live);
    }

    // ---- grant ------------------------------------------------------------------------------------------------------------

    /// 8.3, the first step (under `OBJ`, the caller charged the job: `charge_vector`): a route for vector `index` of `domain`, and an
    /// identity for it on the usable hart with the fewest routes, opened at once if that is the calling hart, else asked of its hart.
    /// `NoMemory` (nothing changed): no free route, or no usable hart has a free identity.
    pub fn grant_begin(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        domain: DomainId,
        index: u16,
        job: JobId,
    ) -> Result<VectorRef, IoError> {
        // (the first of the free queue: freed routes join its tail, so a route is not reused at once)
        let n = usize::try_from(self.free_head).map_err(|_| IoError::NoMemory)?;
        if self.free_head == NONE || self.routes.get(n).is_none_or(|r| r.state != RState::Free) {
            return Err(IoError::NoMemory);
        }
        step();
        let nn = self.free_head;
        let di = self.dom_claim(domain.raw()).ok_or(IoError::NoMemory)?;
        let Some(p) = ids.alloc_any(Route::Vector(nn), |f| h.usable(f)) else {
            self.dom_drop_if_empty(di);
            return Err(IoError::NoMemory);
        };
        if Some(p.hart) == h.here() {
            h.open_here(p.id);
            let _ = ids.opened(p);
        } else {
            h.ask(p.hart);
        }
        // (the route leaves the queue)
        let next = self.routes.get(n).map_or(NONE, |r| r.snext);
        self.free_head = next;
        if next == NONE {
            self.free_tail = NONE;
        }
        let r = self.routes.get_mut(n).ok_or(IoError::NoMemory)?;
        let gen = r.gen;
        r.reset(RState::Granting, domain.raw(), index, job);
        let v = VectorRef { n: nn, gen };
        if let Some(c) = self.in_state.get_mut(state_ix(RState::Free)) {
            *c = c.saturating_sub(1);
        }
        if let Some(c) = self.in_state.get_mut(state_ix(RState::Granting)) {
            *c = c.saturating_add(1);
        }
        self.dom_link(di, n);
        self.used = self.used.saturating_add(1);
        self.words.set_aim(v, Some(Some(p)), true);
        Ok(v)
    }

    /// 8.3: the hart a grant chose did not open its identity within the bound. The route takes an identity on the calling hart instead,
    /// opened at once; the one it leaves is retired by its hart when that hart answers. `NoMemory`: the calling hart has no free
    /// identity (the route is unchanged); `BadState`: the route is not granting.
    pub fn grant_here(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        v: VectorRef,
    ) -> Result<(), IoError> {
        if self.at(v).map(|r| r.state) != Some(RState::Granting) {
            return Err(IoError::BadState);
        }
        let route = Route::Vector(v.n);
        let here = h.here().filter(|&f| h.usable(f)).ok_or(IoError::NoMemory)?;
        let id = ids.alloc(here, route).ok_or(IoError::NoMemory)?;
        let new = Place { hart: here, id };
        loop {
            let old = ids
                .places_of(route)
                .find(|&(p, s)| p != new && !matches!(s, Slot::Retiring { .. }))
                .map(|(p, _)| p);
            let Some(p) = old else { break };
            if ids.end(p).is_err() {
                break;
            }
            h.ask(p.hart);
        }
        h.open_here(id);
        let _ = ids.opened(new);
        let busy = self.at(v).is_some_and(|r| r.busy);
        self.words.set_aim(v, Some(Some(new)), busy);
        Ok(())
    }

    /// Is the grant's identity open? `Ok(Some)`: open (and where); `Ok(None)`: not yet; `BadState`: the route ended (the domain was
    /// destroyed meanwhile).
    pub fn grant_ready(&self, ids: &MsiIds, v: VectorRef) -> Result<Option<Place>, IoError> {
        let r = self.at(v).ok_or(IoError::BadState)?;
        if r.state != RState::Granting {
            return Err(IoError::BadState);
        }
        Ok(current(ids, v.n).and_then(|(p, ready)| ready.then_some(p)))
    }

    /// 8.3, under `OBJ` then `IOMMU`: the entry, naming the grant's open identity (`IoDomains::vector_grant`). The fence's ticket.
    /// `NotDone`: the identity is not open yet (it moved: a hart went offline). The store's errors otherwise.
    #[allow(clippy::too_many_arguments)]
    pub fn grant_write<D: DomDir, M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        ids: &MsiIds,
        h: &dyn Harts,
        store: &mut Io<'_, D, R>,
        mem: &M,
        frames: &mut F,
        v: VectorRef,
    ) -> Result<Ticket, IoError> {
        let Some(p) = self.grant_ready(ids, v)? else {
            // (the identity it waits for, for the lock-free look of the next wait: ODV4)
            let busy = self.at(v).is_some_and(|r| r.busy);
            self.words
                .set_aim(v, Some(current(ids, v.n).map(|(p, _)| p)), busy);
            return Err(IoError::NotDone);
        };
        let r = self.at(v).ok_or(IoError::BadState)?;
        let (d, index) = (DomainId::from_raw(r.domain), r.index);
        let (t, file) = store.vector_grant(mem, frames, d, index, h.file_page(p.hart), p.id)?;
        if let Some(r) = self.at_mut(v) {
            r.file = file;
            r.target = Some(p);
        }
        Ok(t)
    }

    /// The fence of a grant's or a move's entry write has completed: the entry names the identity written (`Live` for a grant),
    /// and every identity the route moved away from is retired now (IO10). `Ok(false)`: the write did not take effect as a grant or a
    /// move (a revoke or the domain's destruction took the vector). `NotDone` before the fence.
    pub fn fenced<D: DomDir, R: Regs>(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        store: &mut Io<'_, D, R>,
        v: VectorRef,
    ) -> Result<bool, IoError> {
        let Some(r) = self.at(v) else {
            return Ok(false);
        };
        let (d, index) = (DomainId::from_raw(r.domain), r.index);
        let done = store.vector_fenced(d, index)?;
        self.words.set_aim(v, None, false);
        let Some(r) = self.at_mut(v) else {
            return Ok(false);
        };
        r.busy = false;
        if !done || !matches!(r.state, RState::Granting | RState::Live) {
            return Ok(false);
        }
        r.named = r.target.take();
        let named = r.named;
        self.set_state(usize::try_from(v.n).unwrap_or(usize::MAX), RState::Live);
        if current(ids, v.n).is_some_and(|(p, ready)| !ready || Some(p) != named) {
            self.resettle = true;
            self.queue_settle(v.n);
        }
        // (the identities the route moved away from: no entry names them any more, cached or not: retired by their harts now)
        loop {
            let next = ids
                .places_of(Route::Vector(v.n))
                .find(|&(p, s)| matches!(s, Slot::Moved { .. }) && Some(p) != named)
                .map(|(p, _)| p);
            let Some(p) = next else { break };
            let _ = ids.drained(p);
            h.ask(p.hart);
        }
        Ok(true)
    }

    /// A grant's or a move's fence will not complete (6.4): the vector is leaked (IO8): its identities are never retired (an entry
    /// that names one may stay cached), and its charge stays.
    pub fn abandon<D: DomDir, R: Regs, M: PhysMem64>(
        &mut self,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
    ) {
        let Some(r) = self.at(v) else {
            return;
        };
        let (d, index) = (DomainId::from_raw(r.domain), r.index);
        if store.vector_abandon(d, index) {
            self.leak(mem, v);
        }
    }

    /// Leak route `v` (IO8). Its file is disabled first (its frame is kept, never freed: writing it is safe), so a device that goes
    /// on sending to an entry still cached sets a pending bit and sends no notice: a leaked vector cannot flood a hart (8.4).
    fn leak<M: PhysMem64>(&mut self, mem: &M, v: VectorRef) {
        let Some(r) = self.at_mut(v) else {
            return;
        };
        if matches!(r.state, RState::Leaked | RState::Spent | RState::Dead) {
            return;
        }
        let was_revoking = r.state == RState::Revoking;
        let file = r.file;
        r.busy = false;
        self.set_state(usize::try_from(v.n).unwrap_or(usize::MAX), RState::Leaked);
        self.words.clear_aim(v);
        if was_revoking {
            // (a leaked route is not given back: nothing is owed for it any more)
            self.owed.fetch_sub(1, Ordering::SeqCst);
        }
        self.leaked = self.leaked.saturating_add(1);
        self.words.clear_place(v);
        // (the end is published first, then the file is switched off: a reader inside the file's operation switches it off itself if it ends after the disable, `off_if_gone`)
        self.publish(usize::try_from(v.n).unwrap_or(usize::MAX));
        if let Ok(f) = Mrif::new(file) {
            let _ = f.disable(mem, VECTOR_DATA);
        }
    }

    /// The grant failed before its entry was written (no object, an error to return): the route ends, its identity is retired, and
    /// its charge comes back through `take_spent` like any route's.
    pub fn grant_cancel(&mut self, ids: &mut MsiIds, h: &mut dyn Harts, v: VectorRef) {
        if self.at(v).is_some_and(|r| r.state == RState::Granting) {
            self.end(ids, h, v);
        }
    }

    /// 8.3, the end (ODV3, P14 (ii)): the interrupt object `obj` (of the kind vector, naming `vr`) was made **before this call, with no `AIA`** (its handle is in the caller's
    /// table); under this one hold of the table, the route is checked still live (its state and generation) **and the object still live** (one take of its lock, which the order
    /// allows under `AIA`), then it names the object, the file is armed and a message that came before fires the object at once. [`Attached::Refused`]: the route is no longer
    /// live (a revoke or its domain's destruction came between the object's creation and here): the caller closes the new handle (the object's burial calls `revoke_begin`, which
    /// does nothing for a route that never had the object) and answers BAD_STATE. [`Attached::ObjectGone`]: the route is live, but the object was closed already (a thread of the
    /// caller guessed the handle): its burial ran before the route named it and did nothing, so the caller revokes the route as an orphan, in this same hold.
    pub fn attach<M: PhysMem64>(
        &mut self,
        view: &mut crate::observe::View<'_, crate::ipc::KObj>,
        mem: &M,
        vr: VectorRef,
        obj: ObjId,
    ) -> Attached {
        let Some(r) = self.at_mut(vr).filter(|r| r.state == RState::Live) else {
            return Attached::Refused;
        };
        // (`fault-attach-no-live-check`, a negative control: the object is not looked at, and a dead one is attached)
        #[cfg(not(feature = "fault-attach-no-live-check"))]
        if !crate::ipc_dev::interrupt_is_vector(view, obj, vr) {
            return Attached::ObjectGone;
        }
        r.obj = Some(obj);
        let file = r.file;
        self.publish(usize::try_from(vr.n).unwrap_or(usize::MAX));
        self.words.set_unplaced(vr);
        // (`fault-attach-split-takes`, a negative control: the arm, then the fire in a take of its own, as before ODV2 review: a notice between them leaves the file
        // enabled and the object fired)
        if cfg!(feature = "fault-attach-split-takes") {
            if file_arm(mem, file) {
                crate::ipc::interrupt_vector_fire_in(view, obj);
            }
            return Attached::Done;
        }
        // (one take of the object's lock for the arm, the claim and the fire: D5)
        crate::ipc::interrupt_vector_arm_in(view, obj, vr, || file_arm(mem, file));
        Attached::Done
    }

    // ---- delivery ---------------------------------------------------------------------------------------------------------
    // (the notice, the acknowledgement and the first wait are free functions over the shared words: `notice_in`, `ack_in`, `RouteWords::claim_place`)

    // ---- moves --------------------------------------------------------------------------------------------------------------

    /// A move to the calling hart (`interrupt_deliver_here`, a first wait or acknowledgement), the first step: [`Vectors::move_to`] with the calling hart's file.
    pub fn move_here(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        v: VectorRef,
    ) -> Result<Moved, MoveError> {
        let Some(here) = h.here() else {
            return Ok(Moved::Stays);
        };
        self.move_to(ids, h, v, here)
    }

    /// A move to file `to` (the calling hart's, or a hart the device worker places a vector on, ODV2): an identity there, opened at once when `to` is the calling hart's
    /// file and asked of its hart otherwise (the old one is Moved: still routed to the vector until the entry's rewrite is fenced). Then `retarget_begin` (which waits
    /// for the identity to be open), the fence and `fenced`, with the route busy meanwhile. `NoMemory`: `to` has no free identity or is not usable.
    pub fn move_to(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        v: VectorRef,
        to: u16,
    ) -> Result<Moved, MoveError> {
        let r = self.at(v).ok_or(MoveError::Dead)?;
        if r.state != RState::Live {
            return Err(MoveError::Dead);
        }
        if r.busy {
            return Err(MoveError::Busy);
        }
        let (cur, ready) = current(ids, v.n).ok_or(MoveError::Dead)?;
        if !ready {
            // (the identity being opened, for the next wait's lock-free look: ODV4)
            self.words.set_aim(v, Some(Some(cur)), r.busy);
            return Err(MoveError::Busy); // (a hart's evacuation is moving it: let that settle first)
        }
        if cur.hart == to || h.leaving(to) {
            // (where it is asked to be; the entry may still name an identity it moved away from: the retarget follows that)
            return Ok(if r.named == Some(cur) {
                Moved::Stays
            } else {
                self.mark_busy(v);
                Moved::Retarget
            });
        }
        if !h.usable(to) {
            return Err(MoveError::NoMemory);
        }
        let id = ids.move_to(cur, to).ok_or(MoveError::NoMemory)?;
        let p = Place { hart: to, id };
        if h.here() == Some(to) {
            h.open_here(id);
            let _ = ids.opened(p);
        } else {
            h.ask(to);
        }
        self.mark_busy(v);
        self.words.set_aim(v, Some(Some(p)), true);
        Ok(Moved::Retarget)
    }

    fn mark_busy(&mut self, v: VectorRef) {
        if let Some(r) = self.at_mut(v) {
            r.busy = true;
            self.words.set_aim(v, None, true);
        }
    }

    /// A move whose identity a hart's evacuation chose (`IoDomains` is not involved yet): a live vector that is not busy and whose
    /// entry does not name its current identity, marked busy for the retarget that follows. One at a time.
    pub fn next_to_settle(&mut self, ids: &MsiIds) -> Option<VectorRef> {
        // (each pop ends an entry that a push made: the walk is the entries, never the table; an entry for a route that is not stale any more is dropped, and a route
        // that is busy will push itself again when its move ends: `fenced`, `unbusy`)
        while self.settle_head != NONE {
            step();
            let n = self.settle_head;
            let k = usize::try_from(n).ok()?;
            let r = self.routes.get_mut(k)?;
            self.settle_head = r.qnext;
            r.qnext = NONE;
            r.queued = false;
            if r.state != RState::Live || r.busy {
                continue;
            }
            let named = r.named;
            if current(ids, n).is_some_and(|(p, ready)| !ready || Some(p) != named) {
                let v = self.by_n(n)?;
                self.mark_busy(v);
                return Some(v);
            }
        }
        None
    }

    /// Route `n` may owe a move: it is put on the settle stack (once).
    fn queue_settle(&mut self, n: u32) {
        let head = self.settle_head;
        let Some(r) = usize::try_from(n).ok().and_then(|k| self.routes.get_mut(k)) else {
            return;
        };
        if r.queued {
            return;
        }
        r.queued = true;
        r.qnext = head;
        self.settle_head = n;
    }

    /// What a hart's evacuation changed (`MsiIds::evacuate`'s report): the route of a vector may owe a move now. Called for each change, under the same lock as the
    /// evacuation.
    pub fn note_evacuated(&mut self, c: &crate::msiid::Evacuated) {
        use crate::msiid::Evacuated;
        let (Evacuated::Cancelled { route, .. }
        | Evacuated::Moved { route, .. }
        | Evacuated::Replaced { route, .. }) = *c;
        if let Route::Vector(n) = route {
            self.queue_settle(n);
        }
    }

    /// A move, the second step, under `OBJ` then `IOMMU`: rewrite the entry's notice target to the route's open identity with one
    /// store (A16), and queue the invalidation and a fence. `Ok(None)`: nothing to rewrite (the entry already names it; the route is
    /// no longer busy). `NotDone`: the identity is not open yet (try again). `BadState`: the vector is being revoked or its domain
    /// destroyed (the route is no longer busy; the revoke or the destruction ends it).
    #[allow(clippy::too_many_arguments)]
    pub fn retarget_begin<D: DomDir, M: PhysMem64, R: Regs>(
        &mut self,
        ids: &MsiIds,
        h: &dyn Harts,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
    ) -> Result<Option<Ticket>, IoError> {
        let r = *self.at(v).ok_or(IoError::BadState)?;
        if r.state != RState::Live {
            self.unbusy(v);
            return Err(IoError::BadState);
        }
        let Some((p, ready)) = current(ids, v.n) else {
            self.unbusy(v);
            return Err(IoError::BadState);
        };
        if !ready {
            self.words.set_aim(v, Some(Some(p)), r.busy);
            return Err(IoError::NotDone);
        }
        if r.named == Some(p) {
            self.unbusy(v);
            return Ok(None);
        }
        let (d, index) = (DomainId::from_raw(r.domain), r.index);
        match store.vector_retarget(mem, d, index, h.file_page(p.hart), p.id) {
            Ok(t) => {
                if let Some(r) = self.at_mut(v) {
                    r.target = Some(p);
                }
                Ok(Some(t))
            }
            Err(e) => {
                self.unbusy(v);
                Err(e)
            }
        }
    }

    /// Did a fence complete naming an identity its route had moved away from since the last look (the moves are to be settled)?
    pub fn take_resettle(&mut self) -> bool {
        core::mem::replace(&mut self.resettle, false)
    }

    /// Give up a move before its entry write (the caller could not wait for an identity to open).
    pub fn unbusy(&mut self, v: VectorRef) {
        if let Some(r) = self.at_mut(v) {
            r.busy = false;
            self.words.set_aim(v, None, false);
            // (the move it gave up is still owed)
            self.queue_settle(v.n);
        }
    }

    // ---- revoke and destruction -------------------------------------------------------------------------------------------------

    /// The last handle of route `v`'s vector object went (its cleanup, under `OBJ` then `IOMMU`; a route has one object, ever): 8.5 revoke, steps 1 to 3 (the enable bit
    /// cleared, the entry invalid, the invalidation and a fence queued: `IoDomains::vector_revoke`). The fence's ticket, for
    /// `revoke_end` (the kernel's drain waits for it with no lock held). `None`: nothing to wait for (a dead or leaked vector, or
    /// its domain's destruction has begun: that ends the route).
    pub fn revoke_begin<D: DomDir, M: PhysMem64, R: Regs>(
        &mut self,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
    ) -> Option<Ticket> {
        self.revoke(store, mem, v, true)
    }

    /// A live vector the grant could not give an object (the handle table was full): revoked as a closed one is.
    pub fn revoke_orphan<D: DomDir, M: PhysMem64, R: Regs>(
        &mut self,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
    ) -> Option<Ticket> {
        self.revoke(store, mem, v, false)
    }

    fn revoke<D: DomDir, M: PhysMem64, R: Regs>(
        &mut self,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
        closing: bool,
    ) -> Option<Ticket> {
        let r = self.at(v).filter(|r| r.obj.is_some() == closing)?;
        let (d, index, state) = (DomainId::from_raw(r.domain), r.index, r.state);
        self.words.clear_place(v);
        if let Some(r) = self.at_mut(v) {
            r.obj = None;
        }
        self.publish(usize::try_from(v.n).unwrap_or(usize::MAX));
        if !matches!(state, RState::Live | RState::Granting) {
            return None;
        }
        let t = store.vector_revoke(mem, d, index)?;
        if self.at(v).is_some() {
            self.set_state(usize::try_from(v.n).unwrap_or(usize::MAX), RState::Revoking);
            self.owed.fetch_add(1, Ordering::SeqCst);
        }
        self.publish(usize::try_from(v.n).unwrap_or(usize::MAX));
        Some(t)
    }

    /// The first revoke whose fence nobody has completed yet (the kernel's drain completes them: `revoke_end`): the head of the revoking list.
    pub fn next_revoking(&self) -> Option<VectorRef> {
        let r = self.routes.get(usize::try_from(self.rev_head).ok()?)?;
        Some(VectorRef {
            n: self.rev_head,
            gen: r.gen,
        })
    }

    /// Revoking route `v` goes to the back of the revoking list (the drain could not end it now: a revoke of a domain in the middle of its destruction ends with the
    /// destruction, so it must not hold up the revokes behind it).
    pub fn revoking_to_back(&mut self, v: VectorRef) {
        if self.at(v).is_some_and(|r| r.state == RState::Revoking) {
            let k = usize::try_from(v.n).unwrap_or(usize::MAX);
            if self.rev_tail != v.n {
                self.rev_unlink(k);
                self.rev_push(k);
            }
        }
    }

    /// The revoke after route `v` on the revoking list (the drain that cannot complete `v` yet goes on to the next): `None` at the end, or when `v` is not revoking any more
    /// (the drain's position is lost: it starts again at [`Vectors::next_revoking`]).
    pub fn revoking_after(&self, v: VectorRef) -> Option<VectorRef> {
        let r = self.at(v).filter(|r| r.state == RState::Revoking)?;
        let next = self.routes.get(usize::try_from(r.snext).ok()?)?;
        Some(VectorRef {
            n: r.snext,
            gen: next.gen,
        })
    }

    /// 8.5 revoke, the end, once the fence has completed (under `OBJ` then `IOMMU`): the file freed by the store (its stray bits
    /// counted), then the route's identities end and are retired by their harts (IO10: after the fence). `NotDone` before the fence.
    #[allow(clippy::too_many_arguments)]
    pub fn revoke_end<D: DomDir, R: Regs, M: PhysMem64, F: TableFrames>(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        store: &mut Io<'_, D, R>,
        mem: &M,
        frames: &mut F,
        v: VectorRef,
    ) -> Result<(), IoError> {
        let Some(r) = self.at(v).filter(|r| r.state == RState::Revoking) else {
            return Ok(());
        };
        let (d, index) = (DomainId::from_raw(r.domain), r.index);
        store.vector_revoked(mem, frames, d, index)?;
        self.end(ids, h, v);
        Ok(())
    }

    /// A revoke's fence will not complete: the vector is leaked (IO8).
    pub fn revoke_abandon<D: DomDir, R: Regs, M: PhysMem64>(
        &mut self,
        store: &mut Io<'_, D, R>,
        mem: &M,
        v: VectorRef,
    ) {
        if self.at(v).is_some_and(|r| r.state == RState::Revoking) {
            self.abandon(store, mem, v);
        }
    }

    /// End route `v`: every identity it has (Opening, Live, Moved) is Retiring, and its harts are asked to retire them. Dead.
    fn end(&mut self, ids: &mut MsiIds, h: &mut dyn Harts, v: VectorRef) {
        let route = Route::Vector(v.n);
        loop {
            let next = ids
                .places_of(route)
                .find(|(_, s)| !matches!(s, Slot::Retiring { .. }))
                .map(|(p, _)| p);
            let Some(p) = next else { break };
            if ids.end(p).is_err() {
                break; // (not reached: every state but Free and Retiring ends)
            }
        }
        // (each hart once, without allocating: this path cannot fail, KT9. A route has a handful of places, so "no earlier place is on this hart" is the set; a
        // `u64` mask would stop at hart 63, OD279)
        ask_each_hart(ids, h, route);
        let counted = self
            .at(v)
            .is_some_and(|r| matches!(r.state, RState::Revoking | RState::Dead | RState::Spent));
        if self.at(v).is_some() {
            self.set_state(usize::try_from(v.n).unwrap_or(usize::MAX), RState::Dead);
        }
        if let Some(r) = self.at_mut(v) {
            r.busy = false;
            r.named = None;
            r.target = None;
            if !counted {
                // (a route that was revoking was counted when its revoke began)
                self.owed.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.words.clear_place(v);
        self.words.clear_aim(v);
        self.publish(usize::try_from(v.n).unwrap_or(usize::MAX));
        self.check_spent(ids, v);
    }

    fn check_spent(&mut self, ids: &MsiIds, v: VectorRef) {
        if self.at(v).is_some_and(|r| r.state == RState::Dead)
            && ids.places_of(Route::Vector(v.n)).next().is_none()
        {
            self.set_state(usize::try_from(v.n).unwrap_or(usize::MAX), RState::Spent);
            self.spent = self.spent.saturating_add(1);
        }
    }

    /// An identity of route `Route::Vector(n)` was retired by its hart (the kernel's interrupt path, after `MsiIds::retired`): a dead
    /// route whose last identity this was is spent. True if it became spent (its charge is due: `take_spent`).
    pub fn retired(&mut self, ids: &MsiIds, n: u32) -> bool {
        let Some(v) = self.by_n(n) else {
            return false;
        };
        let before = self.spent;
        self.check_spent(ids, v);
        self.spent > before
    }

    /// A spent route: freed now (its generation moves on, so its object is dead for good); its job is returned, for the caller to
    /// give back the vector's charge (`credit_vector`, the ledger under `OBJ`).
    pub fn take_spent(&mut self) -> Option<JobId> {
        let r = self.take_spent_term().map(|(job, _)| job);
        if r.is_some() {
            // (this taker's caller credits at once: the count of what is owed follows)
            self.credited();
        }
        r
    }

    /// [`Vectors::take_spent`], and also the name of the domain's object when this was the last route of a domain whose destruction is over: the object is
    /// then TERMINATED (the destruction, every vector's identity retired and every charge credited, is complete).
    pub fn take_spent_term(&mut self) -> Option<(JobId, Option<[u64; 2]>)> {
        if self.spent == 0 {
            return None;
        }
        // (the top of the spent stack)
        step();
        let k = usize::try_from(self.spent_head).ok()?;
        let r = self.routes.get(k)?;
        let (job, domain, next) = (r.job, r.domain, r.snext);
        self.spent_head = next;
        // (the domain's list: its last route is the one that says the domain's object is TERMINATED, if the destruction is over)
        let term = self
            .dom_ix(domain)
            .and_then(|ix| self.doms.get(ix))
            .and_then(|e| e.term);
        self.dom_unlink(k);
        let last = term.filter(|_| {
            self.dom_ix(domain)
                .and_then(|ix| self.doms.get(ix))
                .is_none_or(|e| e.count == 0)
        });
        let r = self.routes.get_mut(k)?;
        *r = VecRoute {
            gen: r.gen.wrapping_add(1),
            // (a route on the settle stack stays on it: the entry is dropped when popped)
            queued: r.queued,
            qnext: r.qnext,
            ..FREE
        };
        if let Some(c) = self.in_state.get_mut(state_ix(RState::Spent)) {
            *c = c.saturating_sub(1);
        }
        if let Some(c) = self.in_state.get_mut(state_ix(RState::Free)) {
            *c = c.saturating_add(1);
        }
        self.free_push(k);
        self.publish(k);
        self.spent = self.spent.saturating_sub(1);
        self.used = self.used.saturating_sub(1);
        Some((job, last))
    }

    /// Domain `d`'s destruction is over on the store's side (its records released and its tables freed, or its fence abandoned: `finish_destroy`), and `tag`
    /// names its object. When none of its routes is left (no vector was ever granted, or every one has been given back), the answer is the tag: the caller
    /// raises TERMINATED now. Otherwise the domain's entry remembers the tag, and the route that is given back last
    /// ([`Vectors::take_spent_term`]) says it. Exactly one of the two says it, whichever finishes last.
    pub fn domain_released(&mut self, d: DomainId, tag: [u64; 2]) -> Option<[u64; 2]> {
        let Some((ix, _)) = self.dom_entry(d.raw()) else {
            return Some(tag);
        };
        if let Some(e) = self.doms.get_mut(ix) {
            e.term = Some(tag);
        }
        None
    }

    /// Domain `d`'s destruction fence has completed (6.3, 10.6 step 4; before the store releases its files): every route of the
    /// domain ends and its identities are retired. A walk of the domain's own routes (the whole of it: [`Vectors::domain_gone_step`] is the sliced one).
    pub fn domain_gone(&mut self, ids: &mut MsiIds, h: &mut dyn Harts, d: DomainId) {
        let mut c = DomainCursor::default();
        while self.domain_gone_step(ids, h, d, &mut c) {}
    }

    /// [`Vectors::domain_gone`] for the next `ROUTE_SLICE` routes at or after the cursor (one hold of `AIA`, a preemption point between two). Whether routes are
    /// left. A route that has not ended stays on its domain's list while the domain is destroyed (a grant against it is refused), so the cursor holds; one that
    /// left (a grant that was cancelled) sends the walk back to the head, over the routes ended already, which cost nothing but their look.
    pub fn domain_gone_step(
        &mut self,
        ids: &mut MsiIds,
        h: &mut dyn Harts,
        d: DomainId,
        c: &mut DomainCursor,
    ) -> bool {
        self.domain_walk(d, c, |v, n, gen, state| {
            if matches!(state, RState::Granting | RState::Live | RState::Revoking) {
                v.end(ids, h, VectorRef { n, gen });
                return true;
            }
            false
        })
    }

    /// Domain `d`'s destruction fence will not complete (6.4): every route of the domain that has not ended is leaked (IO8). A walk of the domain's own routes.
    pub fn domain_leaked<M: PhysMem64>(&mut self, mem: &M, d: DomainId) {
        let mut c = DomainCursor::default();
        while self.domain_leaked_step(mem, d, &mut c) {}
    }

    /// [`Vectors::domain_leaked`] for the next `ROUTE_SLICE` routes (as [`Vectors::domain_gone_step`]).
    pub fn domain_leaked_step<M: PhysMem64>(
        &mut self,
        mem: &M,
        d: DomainId,
        c: &mut DomainCursor,
    ) -> bool {
        self.domain_walk(d, c, |v, n, gen, state| {
            if matches!(state, RState::Granting | RState::Live | RState::Revoking) {
                v.leak(mem, VectorRef { n, gen });
                return true;
            }
            false
        })
    }

    /// The walk of the two: `act` on each route of the domain's list from the cursor (it says whether it did something, which counts toward the slice).
    fn domain_walk(
        &mut self,
        d: DomainId,
        c: &mut DomainCursor,
        mut act: impl FnMut(&mut Vectors, u32, u32, RState) -> bool,
    ) -> bool {
        let Some((_, e)) = self.dom_entry(d.raw()) else {
            return false;
        };
        let valid = |v: &Vectors, n: u32| {
            v.routes.get(n as usize).is_some_and(|r| {
                r.domain == d.raw() && !matches!(r.state, RState::Free | RState::Leaked)
            })
        };
        let mut cur = if c.started && c.next != NONE && valid(self, c.next) {
            c.next
        } else if c.started && c.next == NONE {
            return false;
        } else {
            e.head
        };
        c.started = true;
        let (mut done, mut looked) = (0usize, 0usize);
        while let Some(r) = self.routes.get(cur as usize).filter(|_| cur != NONE) {
            // (a hold is bounded by the routes it acts on and by the routes it looks at: those ended already, or those it passes after a restart, are looks)
            if done >= ROUTE_SLICE || looked >= 4 * ROUTE_SLICE {
                c.next = cur;
                return true;
            }
            step();
            looked = looked.saturating_add(1);
            let (next, gen, state) = (r.dnext, r.gen, r.state);
            if act(self, cur, gen, state) {
                done = done.saturating_add(1);
            }
            cur = next;
        }
        c.next = NONE;
        false
    }
}

/// How far a sliced walk of a domain's routes has got (`Vectors::domain_gone_step`, `domain_leaked_step`).
#[derive(Debug, Clone, Copy, Default)]
pub struct DomainCursor {
    next: u32,
    started: bool,
}

/// The routes of a domain a hold of `AIA` ends or leaks at most (IOL5).
pub const ROUTE_SLICE: usize = 64;

/// Counters of the vector routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VecCounts {
    pub used: u64,
    /// Granting, live, revoking or dead (identities not yet all free): the leak oracle wants 0 at the end.
    pub live: u64,
    /// Ended, with identities still retiring.
    pub dead: u64,
    pub leaked: u64,
    pub strays: u64,
    pub unplaced: u64,
    pub spent: u64,
}

/// The identity route `n` is on now: an Opening one (a move or a grant whose hart has not opened it yet; `false`), else its Live one
/// that is not moving (`true`).
fn current(ids: &MsiIds, n: u32) -> Option<(Place, bool)> {
    let mut live = None;
    for (p, s) in ids.places_of(Route::Vector(n)) {
        match s {
            Slot::Opening { .. } => return Some((p, false)),
            Slot::Live { .. } => live = Some(p),
            _ => {}
        }
    }
    live.map(|p| (p, true))
}

/// Ask each hart that holds a place of `route` once, without allocating (a frame of its own: KT13). A route has a handful of places, so "no earlier place is on this
/// hart" is the set; a `u64` mask would stop at hart 63 (OD279).
#[inline(never)]
fn ask_each_hart(ids: &MsiIds, h: &mut dyn Harts, route: Route) {
    for (i, (p, _)) in ids.places_of(route).enumerate() {
        if !ids.places_of(route).take(i).any(|(q, _)| q.hart == p.hart) {
            h.ask(p.hart);
        }
    }
}
