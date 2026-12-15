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
    /// The domain's destruction is over (`Vectors::domain_released`) and this route was one of its last: the name of the domain's object, to be told
    /// TERMINATED when the last such route is given back (`Vectors::take_spent_term`, ODV1).
    term: Option<[u64; 2]>,
}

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
    d.field("term", &s.term);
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
    term: None,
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
    cursor: usize,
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
    pub fn new(n: usize) -> Option<Vectors> {
        let mut routes = Vec::new();
        routes.try_reserve_exact(n).ok()?;
        routes.resize(n, FREE);
        let words = Arc::new(RouteWords::new(n)?);
        Some(Vectors {
            routes,
            cursor: 0,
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
        self.routes
            .iter()
            .filter(|r| matches!(r.state, RState::Revoking | RState::Dead | RState::Spent))
            .count() as u64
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
        let live = self
            .routes
            .iter()
            .filter(|r| {
                matches!(
                    r.state,
                    RState::Granting | RState::Live | RState::Revoking | RState::Dead
                )
            })
            .count() as u64;
        let dead = self
            .routes
            .iter()
            .filter(|r| r.state == RState::Dead)
            .count() as u64;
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
        let len = self.routes.len();
        let n = (0..len)
            .filter_map(|k| self.cursor.wrapping_add(k).checked_rem(len))
            .find(|&k| self.routes.get(k).is_some_and(|r| r.state == RState::Free))
            .ok_or(IoError::NoMemory)?;
        let nn = u32::try_from(n).map_err(|_| IoError::NoMemory)?;
        let p = ids
            .alloc_any(Route::Vector(nn), |f| h.usable(f))
            .ok_or(IoError::NoMemory)?;
        if Some(p.hart) == h.here() {
            h.open_here(p.id);
            let _ = ids.opened(p);
        } else {
            h.ask(p.hart);
        }
        self.cursor = n.wrapping_add(1);
        let r = self.routes.get_mut(n).ok_or(IoError::NoMemory)?;
        *r = VecRoute {
            gen: r.gen,
            state: RState::Granting,
            domain: domain.raw(),
            index,
            job,
            busy: true,
            placed: true,
            ..FREE
        };
        let v = VectorRef { n: nn, gen: r.gen };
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
        r.state = RState::Live;
        let named = r.named;
        if current(ids, v.n).is_some_and(|(p, ready)| !ready || Some(p) != named) {
            self.resettle = true;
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
        r.state = RState::Leaked;
        r.busy = false;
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
        let n = (0..self.routes.len()).find(|&k| {
            let Some(r) = self.routes.get(k) else {
                return false;
            };
            if r.state != RState::Live || r.busy {
                return false;
            }
            let Ok(nn) = u32::try_from(k) else {
                return false;
            };
            current(ids, nn).is_some_and(|(p, ready)| !ready || Some(p) != r.named)
        })?;
        let v = self.by_n(u32::try_from(n).ok()?)?;
        self.mark_busy(v);
        Some(v)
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
        if let Some(r) = self.at_mut(v) {
            r.state = RState::Revoking;
            self.owed.fetch_add(1, Ordering::SeqCst);
        }
        self.publish(usize::try_from(v.n).unwrap_or(usize::MAX));
        Some(t)
    }

    /// A revoke whose fence nobody has completed yet (the kernel's drain completes them: `revoke_end`).
    /// The search starts at route `from` (a drain that cannot complete one yet goes on to the next).
    pub fn next_revoking(&self, from: u32) -> Option<VectorRef> {
        let from = usize::try_from(from).ok()?;
        self.routes
            .iter()
            .enumerate()
            .skip(from)
            .find_map(|(k, r)| {
                (r.state == RState::Revoking).then_some(VectorRef {
                    n: u32::try_from(k).ok()?,
                    gen: r.gen,
                })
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
        if let Some(r) = self.at_mut(v) {
            r.state = RState::Dead;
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
            if let Some(r) = self.at_mut(v) {
                r.state = RState::Spent;
            }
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
        let k = self.routes.iter().position(|r| r.state == RState::Spent)?;
        let r = self.routes.get_mut(k)?;
        let (job, domain, term) = (r.job, r.domain, r.term);
        *r = VecRoute {
            gen: r.gen.wrapping_add(1),
            ..FREE
        };
        self.publish(k);
        self.spent = self.spent.saturating_sub(1);
        self.used = self.used.saturating_sub(1);
        let last = term.filter(|_| self.routes_of(domain) == 0);
        Some((job, last))
    }

    /// The routes of the domain whose raw id is `domain` that still wait for their identities or their charge (every state but free and leaked).
    fn routes_of(&self, domain: u64) -> usize {
        self.routes
            .iter()
            .filter(|r| r.domain == domain && !matches!(r.state, RState::Free | RState::Leaked))
            .count()
    }

    /// Domain `d`'s destruction is over on the store's side (its records released and its tables freed, or its fence abandoned: `finish_destroy`), and `tag`
    /// names its object. When none of its routes is left (no vector was ever granted, or every one has been given back), the answer is the tag: the caller
    /// raises TERMINATED now. Otherwise each route that is left remembers the tag, and the one that is given back last
    /// ([`Vectors::take_spent_term`]) says it. Exactly one of the two says it, whichever finishes last.
    pub fn domain_released(&mut self, d: DomainId, tag: [u64; 2]) -> Option<[u64; 2]> {
        let mut any = false;
        for r in self.routes.iter_mut() {
            if r.domain == d.raw() && !matches!(r.state, RState::Free | RState::Leaked) {
                r.term = Some(tag);
                any = true;
            }
        }
        (!any).then_some(tag)
    }

    /// Domain `d`'s destruction fence has completed (6.3, 10.6 step 4; before the store releases its files): every route of the
    /// domain ends and its identities are retired. Linear in the routes.
    pub fn domain_gone(&mut self, ids: &mut MsiIds, h: &mut dyn Harts, d: DomainId) {
        for k in 0..self.routes.len() {
            let Some(r) = self.routes.get(k) else {
                continue;
            };
            if r.domain != d.raw()
                || !matches!(r.state, RState::Granting | RState::Live | RState::Revoking)
            {
                continue;
            }
            let Ok(n) = u32::try_from(k) else { continue };
            let v = VectorRef { n, gen: r.gen };
            self.end(ids, h, v);
        }
    }

    /// Domain `d`'s destruction fence will not complete (6.4): every route of the domain that has not ended is leaked (IO8).
    pub fn domain_leaked<M: PhysMem64>(&mut self, mem: &M, d: DomainId) {
        for k in 0..self.routes.len() {
            let Some(r) = self.routes.get(k) else {
                continue;
            };
            if r.domain != d.raw()
                || !matches!(r.state, RState::Granting | RState::Live | RState::Revoking)
            {
                continue;
            }
            let Ok(n) = u32::try_from(k) else { continue };
            let v = VectorRef { n, gen: r.gen };
            self.leak(mem, v);
        }
    }
}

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
