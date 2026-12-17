//! Interrupt identities and their routes (IOMMU-SPEC 8.1, invariant IO12; IOMMU4).
//!
//! Every message a hart takes from its IMSIC interrupt file carries an **identity** the kernel allocated, and every allocated identity
//! has one **route**: the inter-hart interrupt, a source the kernel owns, a wired APLIC source behind an interrupt object, or an MSI
//! vector of a device domain. Identities are allocated **per hart** (each hart's file has its own identity space, `riscv,num-ids` of
//! them): identity 0 does not exist and identity 1 is the inter-hart interrupt on every hart, so 2 to `num_ids` are given out.
//!
//! The life of an identity:
//!
//! * `alloc` (or `alloc_any`, or the target half of `move_to`) makes it **Opening**: taken, not yet open in its hart's file. Only that
//!   hart opens it (its own CSR write); `opened` records that it did, and the route is usable from then on (**Live**).
//! * A route that moves (`move_to`) keeps its old identity **Live** until the new one is opened: both route to it meanwhile. `opened`
//!   then makes the old one **Retiring**.
//! * A route that ends (`end`) makes its identity **Retiring** at once.
//! * A **vector** (IOMMU7) is different at the move: its old identity is named by the device's MSI page-table entry until the entry has
//!   been rewritten and the rewrite fenced (IOMMU-SPEC 6.2), so `opened` makes it **Moved**, not Retiring: still routed to the vector,
//!   not counted as a route of its hart, and retired only once the kernel says the fence is done (`drained`). Ending a vector's route
//!   (`end`) ends a Moved identity too, one call each.
//! * A Retiring identity is closed by its hart, which reads and clears its pending bit (delivering a moved route's event if it was
//!   set: the message was sent before the move) and then calls `retired`: only then is the identity **Free**. So an identity is never
//!   given to another route while a message for its old owner can still arrive (IO10's half that is about the hart, IO12).
//!
//! Allocation is next-fit, not lowest-fit: reuse is delayed and the whole identity space is exercised. Everything is sized at
//! construction (from the hart count and `num_ids`): nothing allocates afterwards, so the interrupt and teardown paths that use it
//! never allocate (T177). Pure: no hardware, no locks. **The writer** (`MsiIds`: the kernel keeps it under `AIA`) stores every transition of an identity as one
//! word ([`IdWord`]) and **readers** ([`IdWords`], shared) load that word with no lock (ODV2): no reader needs two words of one identity to agree. Every
//! transition to Opening or Retiring also puts the identity in its file's set of work ([`MsiIds::work`]), after the word is stored, so that the hart does not
//! scan for it.
//!
//! **Indexes** (IOL5, all kept in `MsiIds::set`, the one place an identity's slot changes, and so under the same lock as the writer; they are writer-only, no reader
//! looks at them): for each vector route, the singly linked list of the identities it holds (`head`, `link`: a route holds one to three, in ascending order of hart
//! and identity), and for each hart a bitmap of its Free identities (`free_bits`). `places_of` of a vector route walks its list, and `take` looks for a free identity a
//! word of the bitmap at a time, so neither is a walk of the identity table. Everything is sized at construction: the routes the list heads cover are the routes
//! the kernel's table has (`MsiIds::with_routes`).

use crate::deferred::PendingSet;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// The identity slots visited by the indexed walks (`places_of` of a vector route, `forget_moves`, the link and unlink in `set`) and the bitmap words `take` looks at, since
/// the process began (feature `count-visits`, host tests): independent of how many harts and identities the table has (IOL5).
#[cfg(feature = "count-visits")]
static STEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// See [`STEPS`].
#[cfg(feature = "count-visits")]
pub fn steps() -> u64 {
    STEPS.load(Ordering::Relaxed)
}

#[inline(always)]
fn step() {
    #[cfg(feature = "count-visits")]
    STEPS.fetch_add(1, Ordering::Relaxed);
}

/// No link: the end of a list.
const NONE: u32 = u32::MAX;
/// The words of a hart's bitmap of Free identities: a bit per identity, 2048 of them.
const FREE_WORDS: usize = 32;

/// The inter-hart interrupt's identity on every hart.
pub const IPI: u16 = 1;
/// The most identities an IMSIC interrupt file has (the AIA specification: 63 to 2047).
pub const MAX_IDS: u32 = 2047;

/// Where a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Route {
    /// The inter-hart interrupt (identity 1 of every hart; never allocated, moved or ended).
    Ipi,
    /// A wired APLIC source the kernel owns (never one a process may take).
    Kernel(u32),
    /// A wired APLIC source behind an interrupt object.
    Wired(u32),
    /// An MSI vector (IOMMU-SPEC 8.3): the number is the kernel's name for the vector object.
    Vector(u32),
}

/// An identity on a hart: `hart` is the index of the hart's interrupt file (its place in the IMSIC's list), `id` the identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Place {
    pub hart: u16,
    pub id: u16,
}

/// The state of one identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// Not taken (identity 0 stays here and is never given).
    Free,
    /// Taken for `route`, not yet opened by its hart. `from`: the identity the route is moving away from, if it is a move.
    Opening { route: Route, from: Option<Place> },
    /// Open and routed. `to`: an Opening identity the route is moving to.
    Live { route: Route, to: Option<Place> },
    /// A vector's identity its route moved away from (`to` is Live now), still named by the device's MSI entry until the entry's
    /// rewrite is fenced: still routed to the vector, not retired until `drained` (IOMMU-SPEC 6.2, IO10).
    Moved { route: Route, to: Place },
    /// No longer routed: its hart must close it, read and clear its pending bit, and then report `retired`. `moved`: the route went on
    /// elsewhere (a pending event is still the route's); otherwise the route ended (a pending event belongs to nobody).
    Retiring { route: Route, moved: bool },
}

/// What `evacuate` did, one call per identity it changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evacuated {
    /// An Opening identity on the departing hart was given up (it is Retiring now, `moved` false; its route stays where it was).
    Cancelled { route: Route, at: Place },
    /// A route was moved: `to` is Opening on another hart, `from` stays Live until `to` is opened.
    Moved {
        route: Route,
        from: Place,
        to: Place,
    },
    /// A new route (Opening with no origin: placed there by a hart that was leaving, and not opened yet) was placed again: `from` is
    /// Retiring (`moved` false: nothing was ever aimed at it), and `to` is Opening on another hart. Whoever records the route's
    /// identity must record `to`.
    Replaced {
        route: Route,
        from: Place,
        to: Place,
    },
}

/// What `opened` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    pub route: Route,
    /// The identity the route moved away from, now Retiring: its hart must retire it.
    pub retiring: Option<Place>,
    /// A vector's identity the route moved away from, now Moved: the kernel rewrites the entry, fences, then calls `drained`.
    pub held: Option<Place>,
}

/// The most a route's number may be (a source, or a vector's route number): 24 bits of an [`IdWord`].
pub const MAX_ROUTE_VALUE: u32 = (1 << 24) - 1;

/// One identity's state as a word (ODV2, `docs/reference/INVARIANTS.md` A1): everything a lock-free reader needs of the slot.
///
/// * bits 0-2: the state (0 Free, 1 Opening, 2 Live, 3 Moved, 4 Retiring);
/// * bit 3: `moved` (Retiring: the route went on elsewhere);
/// * bits 4-5: the route's kind (0 inter-hart interrupt, 1 kernel source, 2 wired source, 3 vector);
/// * bits 8-31: the route's number (the source, or the vector route's number: sources are at most 1023 on the APLIC, routes are below 2^24);
/// * bits 32-58: the link's place (the identity in bits 32-42, the hart's file in bits 43-58): Opening's `from`, Live's `to`, Moved's `to`;
/// * bit 59: the link is present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdWord(pub u64);

const ST_FREE: u64 = 0;
const ST_OPENING: u64 = 1;
const ST_LIVE: u64 = 2;
const ST_MOVED: u64 = 3;
const ST_RETIRING: u64 = 4;
const MOVED_BIT: u64 = 1 << 3;
const LINK_BIT: u64 = 1 << 59;
const ID_BITS: u64 = 11;

impl IdWord {
    /// The word of a Free identity.
    pub const FREE: IdWord = IdWord(0);

    fn route_bits(r: Route) -> Option<u64> {
        let (kind, v) = match r {
            Route::Ipi => (0u64, 0u32),
            Route::Kernel(s) => (1, s),
            Route::Wired(s) => (2, s),
            Route::Vector(n) => (3, n),
        };
        (v <= MAX_ROUTE_VALUE).then(|| kind << 4 | u64::from(v) << 8)
    }

    fn link_bits(p: Option<Place>) -> Option<u64> {
        match p {
            None => Some(0),
            Some(p) if u64::from(p.id) < 1 << ID_BITS => {
                Some(LINK_BIT | u64::from(p.id) << 32 | u64::from(p.hart) << (32 + ID_BITS))
            }
            Some(_) => None,
        }
    }

    /// The word of `s`. `None` when the slot does not fit (a route number of 2^24 or more, an identity of 2048 or more).
    pub fn encode(s: Slot) -> Option<IdWord> {
        Some(IdWord(match s {
            Slot::Free => ST_FREE,
            Slot::Opening { route, from } => {
                ST_OPENING | Self::route_bits(route)? | Self::link_bits(from)?
            }
            Slot::Live { route, to } => ST_LIVE | Self::route_bits(route)? | Self::link_bits(to)?,
            Slot::Moved { route, to } => {
                ST_MOVED | Self::route_bits(route)? | Self::link_bits(Some(to))?
            }
            Slot::Retiring { route, moved } => {
                ST_RETIRING | Self::route_bits(route)? | if moved { MOVED_BIT } else { 0 }
            }
        }))
    }

    fn route(self) -> Option<Route> {
        let v = ((self.0 >> 8) & u64::from(MAX_ROUTE_VALUE)) as u32;
        Some(match (self.0 >> 4) & 3 {
            0 => Route::Ipi,
            1 => Route::Kernel(v),
            2 => Route::Wired(v),
            _ => Route::Vector(v),
        })
    }

    fn link(self) -> Option<Place> {
        (self.0 & LINK_BIT != 0).then_some(Place {
            id: ((self.0 >> 32) & ((1 << ID_BITS) - 1)) as u16,
            hart: ((self.0 >> (32 + ID_BITS)) & 0xffff) as u16,
        })
    }

    /// The slot this word holds. `None` for a word no `encode` makes.
    pub fn decode(self) -> Option<Slot> {
        let route = self.route()?;
        Some(match self.0 & 7 {
            ST_FREE => Slot::Free,
            ST_OPENING => Slot::Opening {
                route,
                from: self.link(),
            },
            ST_LIVE => Slot::Live {
                route,
                to: self.link(),
            },
            ST_MOVED => Slot::Moved {
                route,
                to: self.link()?,
            },
            ST_RETIRING => Slot::Retiring {
                route,
                moved: self.0 & MOVED_BIT != 0,
            },
            _ => return None,
        })
    }
}

/// Every identity's word, shared between the writer ([`MsiIds`], under the route table's lock, storing with `Release`) and any number of readers (loading with
/// `Acquire`, no lock): sized once, never grown, never freed (ODV2).
#[derive(Debug)]
pub struct IdWords {
    harts: u16,
    num_ids: u16,
    words: Box<[crate::sync::AtomicU64]>,
}

impl IdWords {
    fn index(&self, p: Place) -> Option<usize> {
        if p.hart >= self.harts || p.id > self.num_ids {
            return None;
        }
        usize::from(p.hart)
            .checked_mul(usize::from(self.num_ids).checked_add(1)?)?
            .checked_add(usize::from(p.id))
    }

    /// The state of identity `p` as the last transition stored it (`None`: no such identity). No lock: one load.
    pub fn slot(&self, p: Place) -> Option<Slot> {
        IdWord(self.words.get(self.index(p)?)?.load(Ordering::Acquire)).decode()
    }

    fn store(&self, p: Place, s: Slot) {
        // (`take` refuses a route whose number does not fit, so every slot a transition writes encodes)
        if let (Some(i), Some(w)) = (self.index(p), IdWord::encode(s)) {
            if let Some(c) = self.words.get(i) {
                // (`fault-idword-transient-free`, the negative control of `msiid_words_concurrency`: the word is freed before it is written, so a reader can see a free
                // identity in the middle of a transition)
                if cfg!(feature = "fault-idword-transient-free") {
                    c.store(IdWord::FREE.0, Ordering::Release);
                }
                c.store(w.0, Ordering::Release);
            }
        }
    }
}

/// The identities of every hart's interrupt file and their routes.
pub struct MsiIds {
    harts: u16,
    num_ids: u16,
    /// `harts * (num_ids + 1)` words, hart-major: the slots, shared with the readers.
    slots: Arc<IdWords>,
    /// Per hart: the identities its hart has work on (Opening: to open; Retiring: to close and retire), set after the word of every transition to either.
    work: Arc<Vec<PendingSet>>,
    /// Per hart: where the next-fit search starts.
    cursor: Vec<u16>,
    /// Per hart: Free identities (2 to `num_ids`).
    free: Vec<u16>,
    /// Per hart: Opening and Live identities other than the inter-hart one (what placement balances).
    routes: Vec<u16>,
    /// One per identity (hart-major, as `slots`): the next identity, by index, of the same vector route's list; `NONE` at the end (IOL5).
    link: Box<[u32]>,
    /// One per vector route: the first identity (by index) of its list, `NONE` for no identity. Its length is the most routes a vector may have.
    head: Box<[u32]>,
    /// `FREE_WORDS` words a hart: a bit for each Free identity (2 to `num_ids`).
    free_bits: Box<[u64]>,
}

impl core::fmt::Debug for MsiIds {
    /// The sizes, not the tables (the indexes are as long as the identities).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MsiIds")
            .field("harts", &self.harts)
            .field("num_ids", &self.num_ids)
            .field("routes", &self.head.len())
            .finish_non_exhaustive()
    }
}

/// The vector route a slot belongs to.
fn vector_of_slot(s: Option<Slot>) -> Option<u32> {
    match s? {
        Slot::Free => None,
        Slot::Opening { route, .. }
        | Slot::Live { route, .. }
        | Slot::Moved { route, .. }
        | Slot::Retiring { route, .. } => match route {
            Route::Vector(n) => Some(n),
            _ => None,
        },
    }
}

/// The identities of one vector route, in ascending order of hart and identity ([`MsiIds::places_of`]); or, for another route, the walk of every identity.
struct PlacesOf<'a> {
    ids: &'a MsiIds,
    /// `Some(next index)`: a list. `None`: the scan.
    list: Option<u32>,
    scan: u32,
    route: Route,
}

impl Iterator for PlacesOf<'_> {
    type Item = (Place, Slot);

    fn next(&mut self) -> Option<(Place, Slot)> {
        if let Some(cur) = self.list.as_mut() {
            while *cur != NONE {
                step();
                let p = self.ids.place_at(*cur);
                *cur = self.ids.link.get(*cur as usize).copied().unwrap_or(NONE);
                if let Some(s) = self.ids.slot(p) {
                    return Some((p, s));
                }
            }
            return None;
        }
        let per = u32::from(self.ids.num_ids) + 1;
        let total = u32::from(self.ids.harts).saturating_mul(per);
        while self.scan < total {
            step();
            let p = self.ids.place_at(self.scan);
            self.scan = self.scan.saturating_add(1);
            if p.id < 2 {
                continue;
            }
            let Some(s) = self.ids.slot(p) else { continue };
            let r = match s {
                Slot::Free => continue,
                Slot::Opening { route, .. }
                | Slot::Live { route, .. }
                | Slot::Moved { route, .. }
                | Slot::Retiring { route, .. } => route,
            };
            if r == self.route {
                return Some((p, s));
            }
        }
        None
    }
}

impl MsiIds {
    /// The identities of `harts` interrupt files of `num_ids` identities each (1 to `num_ids`; 1 is the inter-hart interrupt).
    /// `None` for no harts, more harts than a hart index can name, or `num_ids` outside 2 to `MAX_IDS`.
    pub fn new(harts: usize, num_ids: u32) -> Option<MsiIds> {
        // (the kernel's table: twice the identities of every file)
        let routes = harts
            .checked_mul(usize::try_from(num_ids).ok()?)?
            .checked_mul(2)?;
        MsiIds::with_routes(harts, num_ids, routes)
    }

    /// [`MsiIds::new`] for a machine whose route table has `routes` vector routes (`Route::Vector(n)` with `n < routes`; a vector with a larger number is refused an identity).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the identity table is made once, at boot)
    pub fn with_routes(harts: usize, num_ids: u32, routes: usize) -> Option<MsiIds> {
        let h = u16::try_from(harts).ok().filter(|&h| h > 0)?;
        if !(2..=MAX_IDS).contains(&num_ids) {
            return None;
        }
        let n = u16::try_from(num_ids).ok()?;
        let per = usize::from(n).checked_add(1)?;
        let total = per.checked_mul(harts)?;
        let mut words = Vec::new();
        words.try_reserve_exact(total).ok()?;
        words.resize_with(total, || crate::sync::AtomicU64::new(0));
        let slots = Arc::new(IdWords {
            harts: h,
            num_ids: n,
            words: words.into_boxed_slice(),
        });
        for hart in 0..h {
            slots.store(
                Place { hart, id: IPI },
                Slot::Live {
                    route: Route::Ipi,
                    to: None,
                },
            );
        }
        let work = (0..harts).map(|_| PendingSet::new(per)).collect();
        let mut link = Vec::new();
        link.try_reserve_exact(total).ok()?;
        link.resize(total, NONE);
        let mut head = Vec::new();
        head.try_reserve_exact(routes).ok()?;
        head.resize(routes, NONE);
        let mut free_bits = Vec::new();
        free_bits
            .try_reserve_exact(harts.checked_mul(FREE_WORDS)?)
            .ok()?;
        free_bits.resize(harts.checked_mul(FREE_WORDS)?, 0u64);
        for hart in 0..harts {
            for id in 2..=usize::from(n) {
                #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
                // INVARIANT: id <= 2047, so id / 64 < FREE_WORDS and the word is inside the hart's
                {
                    free_bits[hart * FREE_WORDS + id / 64] |= 1u64 << (id % 64);
                }
            }
        }
        Some(MsiIds {
            harts: h,
            num_ids: n,
            slots,
            work: Arc::new(work),
            cursor: alloc::vec![2; harts],
            free: alloc::vec![n.checked_sub(1)?; harts],
            routes: alloc::vec![0; harts],
            link: link.into_boxed_slice(),
            head: head.into_boxed_slice(),
            free_bits: free_bits.into_boxed_slice(),
        })
    }

    /// The index of identity `p` in `link` (hart-major). Only for a place of this table.
    fn flat(&self, p: Place) -> u32 {
        u32::from(p.hart)
            .saturating_mul(u32::from(self.num_ids) + 1)
            .saturating_add(u32::from(p.id))
    }

    /// The identity at index `i` of `link`.
    fn place_at(&self, i: u32) -> Place {
        let per = u32::from(self.num_ids).saturating_add(1);
        Place {
            hart: u16::try_from(i.checked_div(per).unwrap_or(0)).unwrap_or(u16::MAX),
            id: u16::try_from(i.checked_rem(per).unwrap_or(0)).unwrap_or(0),
        }
    }

    /// How many harts.
    pub fn harts(&self) -> u16 {
        self.harts
    }

    /// The identities of each hart's file: 1 to this.
    pub fn num_ids(&self) -> u16 {
        self.num_ids
    }

    /// The words every reader of the identities shares (ODV2): kept by the kernel for good, read with no lock.
    pub fn words(&self) -> Arc<IdWords> {
        Arc::clone(&self.slots)
    }

    /// The per-file sets of the identities to open or retire (one set per file, indexed by identity), shared with the harts that take from them.
    pub fn work(&self) -> Arc<Vec<PendingSet>> {
        Arc::clone(&self.work)
    }

    /// The state of identity `p` (`None`: no such identity).
    pub fn slot(&self, p: Place) -> Option<Slot> {
        self.slots.slot(p)
    }

    /// One store of the whole word of `p`.
    fn set(&mut self, p: Place, s: Slot) {
        let old = vector_of_slot(self.slots.slot(p));
        self.slots.store(p, s);
        let new = vector_of_slot(Some(s));
        if old != new {
            let at = self.flat(p);
            if let Some(n) = old {
                self.unlink_place(n, at);
            }
            if let Some(n) = new {
                self.link_place(n, at);
            }
        }
        // (the bitmap of Free identities)
        let (w, bit) = (
            usize::from(p.hart)
                .saturating_mul(FREE_WORDS)
                .saturating_add(usize::from(p.id) / 64),
            1u64 << (p.id % 64),
        );
        if let Some(word) = self.free_bits.get_mut(w) {
            if s == Slot::Free {
                *word |= bit;
            } else {
                *word &= !bit;
            }
        }
    }

    /// Put identity `at` on vector route `n`'s list, in ascending order (a route holds one to three).
    fn link_place(&mut self, n: u32, at: u32) {
        let Some(first) = self.head.get(n as usize).copied() else {
            return;
        };
        let mut prev = NONE;
        let mut cur = first;
        while cur != NONE && cur < at {
            step();
            prev = cur;
            cur = self.link.get(cur as usize).copied().unwrap_or(NONE);
        }
        if let Some(l) = self.link.get_mut(at as usize) {
            *l = cur;
        }
        if prev == NONE {
            if let Some(h) = self.head.get_mut(n as usize) {
                *h = at;
            }
        } else if let Some(l) = self.link.get_mut(prev as usize) {
            *l = at;
        }
    }

    /// Take identity `at` off vector route `n`'s list.
    fn unlink_place(&mut self, n: u32, at: u32) {
        let Some(first) = self.head.get(n as usize).copied() else {
            return;
        };
        let mut prev = NONE;
        let mut cur = first;
        while cur != NONE && cur != at {
            step();
            prev = cur;
            cur = self.link.get(cur as usize).copied().unwrap_or(NONE);
        }
        if cur == NONE {
            debug_assert!(false, "an identity of a vector route is on its list");
            return;
        }
        let next = self.link.get(at as usize).copied().unwrap_or(NONE);
        if prev == NONE {
            if let Some(h) = self.head.get_mut(n as usize) {
                *h = next;
            }
        } else if let Some(l) = self.link.get_mut(prev as usize) {
            *l = next;
        }
        if let Some(l) = self.link.get_mut(at as usize) {
            *l = NONE;
        }
    }

    /// The first Free identity of `hart` from `lo` to `hi` (both included), a word of the bitmap at a time.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: hi <= num_ids <= 2047, so the words are inside the hart's FREE_WORDS; the shifts are below 64
    fn first_free(&self, hart: u16, lo: u16, hi: u16) -> Option<u16> {
        if lo > hi {
            return None;
        }
        let base = usize::from(hart) * FREE_WORDS;
        for w in usize::from(lo) / 64..=usize::from(hi) / 64 {
            step();
            let mut word = self.free_bits[base + w];
            if w == usize::from(lo) / 64 {
                word &= u64::MAX << (lo % 64);
            }
            if w == usize::from(hi) / 64 {
                word &= u64::MAX >> (63 - hi % 64);
            }
            if word != 0 {
                return Some((w * 64) as u16 + word.trailing_zeros() as u16);
            }
        }
        None
    }

    /// `p`'s hart has work on it: called after the word of a transition to Opening or Retiring is stored (the hart takes the set, then reads the word).
    fn mark(&self, p: Place) {
        if let Some(w) = self.work.get(usize::from(p.hart)) {
            let _ = w.set(usize::from(p.id));
        }
    }

    /// Free identities on `hart` (0 for no such hart).
    pub fn free_on(&self, hart: u16) -> u16 {
        self.free.get(usize::from(hart)).copied().unwrap_or(0)
    }

    /// Free identities on every hart together.
    pub fn free_total(&self) -> u64 {
        self.free.iter().map(|&f| u64::from(f)).sum()
    }

    /// Opening and Live routes on `hart` other than the inter-hart interrupt.
    pub fn routes_on(&self, hart: u16) -> u16 {
        self.routes.get(usize::from(hart)).copied().unwrap_or(0)
    }

    fn count(v: &mut [u16], hart: u16, up: bool) {
        if let Some(c) = v.get_mut(usize::from(hart)) {
            *c = if up {
                c.saturating_add(1)
            } else {
                c.saturating_sub(1)
            };
        }
    }

    /// Take a Free identity on `hart` for `route` (Opening, not a move). Next-fit from the hart's cursor. `None`: the hart has none
    /// free, there is no such hart, or `route` is the inter-hart interrupt (never allocated).
    pub fn alloc(&mut self, hart: u16, route: Route) -> Option<u16> {
        self.take(hart, route, None)
    }

    fn take(&mut self, hart: u16, route: Route, from: Option<Place>) -> Option<u16> {
        if route == Route::Ipi
            || self.free_on(hart) == 0
            || IdWord::encode(Slot::Opening { route, from }).is_none()
        {
            return None;
        }
        if let Route::Vector(n) = route {
            if n as usize >= self.head.len() {
                return None; // (no list for it: the route table has no such route)
            }
        }
        // the identities 2 ..= num_ids, from the cursor round (next-fit): the bitmap's first Free identity at or after the cursor, else the first one before it
        let start = *self.cursor.get(usize::from(hart))?;
        let id = self
            .first_free(hart, start, self.num_ids)
            .or_else(|| self.first_free(hart, 2, start.saturating_sub(1)))?;
        let p = Place { hart, id };
        debug_assert_eq!(self.slot(p), Some(Slot::Free), "the bitmap says Free");
        self.set(p, Slot::Opening { route, from });
        self.mark(p);
        Self::count(&mut self.free, hart, false);
        Self::count(&mut self.routes, hart, true);
        let next = if id >= self.num_ids {
            2
        } else {
            id.checked_add(1)?
        };
        *self.cursor.get_mut(usize::from(hart))? = next;
        Some(id)
    }

    /// The hart `alloc_any` would choose: among the harts `usable` accepts that have a Free identity, the one with the fewest routes
    /// (the lowest index on a tie).
    pub fn best_hart(&self, usable: impl Fn(u16) -> bool) -> Option<u16> {
        (0..self.harts)
            .filter(|&h| usable(h) && self.free_on(h) > 0)
            .min_by_key(|&h| (self.routes_on(h), h))
    }

    /// Take an identity for `route` on the best usable hart (the default placement, IOMMU-SPEC 8.5). `None`: no usable hart has one.
    pub fn alloc_any(&mut self, route: Route, usable: impl Fn(u16) -> bool) -> Option<Place> {
        let hart = self.best_hart(usable)?;
        let id = self.alloc(hart, route)?;
        Some(Place { hart, id })
    }

    /// Move the route of Live identity `from` to a new identity on `hart` (Opening there; `from` stays Live, and both route to it until
    /// the new one is `opened`). `None`, with nothing changed: `from` is not Live, is the inter-hart interrupt, is already moving, `hart`
    /// is its own hart, or `hart` has no Free identity.
    pub fn move_to(&mut self, from: Place, hart: u16) -> Option<u16> {
        let Some(Slot::Live { route, to: None }) = self.slot(from) else {
            return None;
        };
        if route == Route::Ipi || hart == from.hart {
            return None;
        }
        // (the negative control `fault-msiid-free-at-move`: the old identity is freed at the move instead of at its retirement, so a
        // message still on its way to it reaches nobody, or another route: `msiid_model` and `interrupt_moves_do_not_lose_or_leak` must see it)
        if cfg!(feature = "fault-msiid-free-at-move") {
            let id = self.take(hart, route, None)?;
            self.set(from, Slot::Free);
            Self::count(&mut self.free, from.hart, true);
            Self::count(&mut self.routes, from.hart, false);
            return Some(id);
        }
        let id = self.take(hart, route, Some(from))?;
        self.set(
            from,
            Slot::Live {
                route,
                to: Some(Place { hart, id }),
            },
        );
        Some(id)
    }

    /// Hart `p.hart` opened identity `p` in its file: it is Live. If the route was moving, the identity it left is Retiring now (its hart
    /// must retire it: `retiring`). `None`, with nothing changed: `p` was not Opening.
    pub fn opened(&mut self, p: Place) -> Option<Opened> {
        let Some(Slot::Opening { route, from }) = self.slot(p) else {
            return None;
        };
        self.set(p, Slot::Live { route, to: None });
        let from = from.filter(|&f| self.slot(f) == Some(Slot::Live { route, to: Some(p) }));
        if let Some(f) = from {
            if matches!(route, Route::Vector(_)) {
                self.set(f, Slot::Moved { route, to: p });
            } else {
                self.set(f, Slot::Retiring { route, moved: true });
                self.mark(f);
            }
            Self::count(&mut self.routes, f.hart, false);
        }
        let held = from.filter(|_| matches!(route, Route::Vector(_)));
        let retiring = from.filter(|_| !matches!(route, Route::Vector(_)));
        Some(Opened {
            route,
            retiring,
            held,
        })
    }

    /// The fence after the rewrite of the MSI entry that named Moved identity `p` has completed: `p` is Retiring (its route moved on),
    /// and its hart must retire it. `None`, with nothing changed: `p` was not Moved.
    pub fn drained(&mut self, p: Place) -> Option<Route> {
        let Some(Slot::Moved { route, .. }) = self.slot(p) else {
            return None;
        };
        self.set(p, Slot::Retiring { route, moved: true });
        self.mark(p);
        Some(route)
    }

    /// The route of identity `p` ends (an object destroyed, a source given up): `p` is Retiring. A move under way ends with it: the
    /// Opening identity it was moving to is Retiring too, and is returned (its hart must retire it as well). Ending an Opening identity
    /// cancels that move only: the identity it was leaving stays Live. Ending a Moved identity makes it Retiring (its route ended).
    /// `Err`, with nothing changed: `p` is Free, Retiring or the inter-hart interrupt.
    #[allow(clippy::result_unit_err)]
    pub fn end(&mut self, p: Place) -> Result<Option<Place>, ()> {
        match self.slot(p) {
            Some(Slot::Moved { route, .. }) => {
                self.set(
                    p,
                    Slot::Retiring {
                        route,
                        moved: false,
                    },
                );
                self.mark(p);
                Ok(None)
            }
            Some(Slot::Opening { route, from }) => {
                if let Some(f) = from {
                    if self.slot(f) == Some(Slot::Live { route, to: Some(p) }) {
                        self.set(f, Slot::Live { route, to: None });
                    }
                }
                self.set(
                    p,
                    Slot::Retiring {
                        route,
                        moved: false,
                    },
                );
                self.mark(p);
                Self::count(&mut self.routes, p.hart, false);
                Ok(None)
            }
            Some(Slot::Live { route, to }) if route != Route::Ipi => {
                // (the route ends: a message still waiting on an identity it moved away from is nobody's now, not the next owner's of
                // the same source)
                self.forget_moves(route);
                self.set(
                    p,
                    Slot::Retiring {
                        route,
                        moved: false,
                    },
                );
                self.mark(p);
                Self::count(&mut self.routes, p.hart, false);
                let cancelled = to.filter(|&t| {
                    self.slot(t)
                        == Some(Slot::Opening {
                            route,
                            from: Some(p),
                        })
                });
                if let Some(t) = cancelled {
                    self.set(
                        t,
                        Slot::Retiring {
                            route,
                            moved: false,
                        },
                    );
                    self.mark(t);
                    Self::count(&mut self.routes, t.hart, false);
                }
                Ok(cancelled)
            }
            _ => Err(()),
        }
    }

    /// Every identity `route` moved away from and not yet retired becomes one whose route ended (`moved` false). A vector's: its list; another route's: every identity.
    fn forget_moves(&mut self, route: Route) {
        if let Route::Vector(n) = route {
            if let Some(&first) = self.head.get(n as usize) {
                let mut cur = first;
                while cur != NONE {
                    step();
                    let p = self.place_at(cur);
                    cur = self.link.get(cur as usize).copied().unwrap_or(NONE);
                    if self.slot(p) == Some(Slot::Retiring { route, moved: true }) {
                        self.set(
                            p,
                            Slot::Retiring {
                                route,
                                moved: false,
                            },
                        );
                    }
                }
                return;
            }
        }
        for hart in 0..self.harts {
            for id in 2..=self.num_ids {
                step();
                let p = Place { hart, id };
                if self.slot(p) == Some(Slot::Retiring { route, moved: true }) {
                    self.set(
                        p,
                        Slot::Retiring {
                            route,
                            moved: false,
                        },
                    );
                }
            }
        }
    }

    /// Hart `p.hart` closed Retiring identity `p` and cleared its pending bit: it is Free. Returns the route it had and whether that
    /// route had moved on. `None`, with nothing changed: `p` was not Retiring.
    pub fn retired(&mut self, p: Place) -> Option<(Route, bool)> {
        let Some(Slot::Retiring { route, moved }) = self.slot(p) else {
            return None;
        };
        self.set(p, Slot::Free);
        Self::count(&mut self.free, p.hart, true);
        Some((route, moved))
    }

    /// Hart `from` goes offline (IOMMU-SPEC 8.5): every route on it moves to the best hart `usable` accepts (never `from`), and every
    /// move into it is cancelled (a cancelled move whose route sits on a hart `usable` refuses is moved on as well). All or nothing:
    /// `Err` with nothing changed when the other harts have too few Free identities. Each change is reported to `changed`; the Opening
    /// identities it made must be opened by their harts, the Retiring ones retired by theirs.
    #[allow(clippy::result_unit_err)]
    pub fn evacuate(
        &mut self,
        from: u16,
        usable: impl Fn(u16) -> bool,
        mut changed: impl FnMut(Evacuated),
    ) -> Result<(), ()> {
        if from >= self.harts {
            return Err(());
        }
        let ok = |h: u16| h != from && usable(h);
        let mut need: u64 = 0;
        for id in 2..=self.num_ids {
            match self.slot(Place { hart: from, id }) {
                Some(Slot::Live { to: None, .. }) | Some(Slot::Opening { from: None, .. }) => {
                    need = need.saturating_add(1)
                }
                Some(Slot::Opening { from: Some(f), .. }) if !ok(f.hart) => {
                    need = need.saturating_add(1)
                }
                _ => {}
            }
        }
        let supply: u64 = (0..self.harts)
            .filter(|&h| ok(h))
            .map(|h| u64::from(self.free_on(h)))
            .sum();
        if need > supply {
            return Err(());
        }
        for id in 2..=self.num_ids {
            let at = Place { hart: from, id };
            match self.slot(at) {
                Some(Slot::Opening { route, from: None }) => {
                    let hart = self.best_hart(ok).ok_or(())?;
                    let _ = self.end(at);
                    let id = self.alloc(hart, route).ok_or(())?;
                    changed(Evacuated::Replaced {
                        route,
                        from: at,
                        to: Place { hart, id },
                    });
                }
                Some(Slot::Opening {
                    route,
                    from: origin,
                }) => {
                    let _ = self.end(at);
                    changed(Evacuated::Cancelled { route, at });
                    if let Some(o) = origin.filter(|o| !ok(o.hart)) {
                        self.move_away(o, route, &ok, &mut changed)?;
                    }
                }
                Some(Slot::Live { route, to: None }) if route != Route::Ipi => {
                    self.move_away(at, route, &ok, &mut changed)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn move_away(
        &mut self,
        at: Place,
        route: Route,
        ok: &impl Fn(u16) -> bool,
        changed: &mut impl FnMut(Evacuated),
    ) -> Result<(), ()> {
        let hart = self.best_hart(ok).ok_or(())?;
        let id = self.move_to(at, hart).ok_or(())?;
        changed(Evacuated::Moved {
            route,
            from: at,
            to: Place { hart, id },
        });
        Ok(())
    }

    /// Every identity of every hart that `route` has (Opening, Live, Moved or Retiring), with its state, in ascending order of hart and identity. A vector route's
    /// identities are its list (one to three: the walk is as long); another route's walk every identity of the table.
    pub fn places_of(&self, route: Route) -> impl Iterator<Item = (Place, Slot)> + '_ {
        let list = match route {
            Route::Vector(n) => self.head.get(n as usize).copied(),
            _ => None,
        };
        PlacesOf {
            ids: self,
            list,
            scan: 0,
            route,
        }
    }

    /// The indexes against a full scan (IOL5; the models call it after every operation): each vector route's list is exactly the identities that hold it, in ascending
    /// order, and the bitmap of Free identities is exactly the Free ones. `Err` says what differs.
    #[cfg(feature = "count-visits")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a host test's oracle, `count-visits`)
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: a host test's oracle (`count-visits`, never built into the kernel): a full scan, whose panic is the test failing
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        use alloc::format;
        let per = u32::from(self.num_ids) + 1;
        let mut scanned: alloc::collections::BTreeMap<u32, Vec<u32>> =
            alloc::collections::BTreeMap::new();
        for i in 0..u32::from(self.harts) * per {
            let p = self.place_at(i);
            if p.id < 2 {
                continue;
            }
            let s = self.slot(p);
            if let Some(n) = vector_of_slot(s) {
                if n as usize >= self.head.len() {
                    return Err(format!(
                        "{p:?} holds vector route {n}, past the table's {}",
                        self.head.len()
                    ));
                }
                scanned.entry(n).or_default().push(i);
            }
            let free = s == Some(Slot::Free);
            let w = usize::from(p.hart) * FREE_WORDS + usize::from(p.id) / 64;
            let bit = self
                .free_bits
                .get(w)
                .is_some_and(|x| x >> (p.id % 64) & 1 == 1);
            if free != bit {
                return Err(format!("{p:?}: free {free}, bitmap {bit}"));
            }
        }
        for n in 0..self.head.len() {
            let mut listed = Vec::new();
            let mut cur = self.head[n];
            while cur != NONE {
                listed.push(cur);
                if listed.len() > 3 * usize::from(self.harts) + 8 {
                    return Err(format!("route {n}: a list that does not end"));
                }
                cur = self.link[cur as usize];
            }
            let want = scanned.get(&(n as u32)).cloned().unwrap_or_default();
            if listed != want {
                return Err(format!("route {n}: list {listed:?}, scan {want:?}"));
            }
        }
        Ok(())
    }

    /// Every identity of `hart` (2 to `num_ids`) whose hart has work to do: Opening (open it) or Retiring (close and retire it).
    pub fn work_on(&self, hart: u16) -> impl Iterator<Item = (u16, Slot)> + '_ {
        (2..=self.num_ids).filter_map(move |id| match self.slot(Place { hart, id }) {
            Some(s @ (Slot::Opening { .. } | Slot::Retiring { .. })) => Some((id, s)),
            _ => None,
        })
    }
}

/// The identities one hart has claimed from its interrupt file and not yet delivered (up to `MAX_IDS`): filled by the claim, emptied
/// by the delivery under the lock. One per hart, kept in the hart's own record and not on the trap path's stack: a 256-byte set in the
/// frame of every external interrupt deepened each kernel path an interrupt can land on, and that is every one (KT13). Atomics, so
/// that the set needs no `unsafe` to be shared; only its own hart touches it, with interrupts off, so they are never contended.
#[derive(Debug, Default)]
pub struct IdSet([AtomicU64; 32]);

impl IdSet {
    pub const fn new() -> IdSet {
        IdSet([const { AtomicU64::new(0) }; 32])
    }

    /// Add `id` (an identity above `MAX_IDS` is not one: ignored).
    pub fn insert(&self, id: u32) {
        if let Some(w) = self.0.get((id / 64) as usize) {
            w.fetch_or(1u64 << (id % 64), Ordering::Relaxed);
        }
    }

    pub fn contains(&self, id: u32) -> bool {
        self.0
            .get((id / 64) as usize)
            .is_some_and(|w| w.load(Ordering::Relaxed) & (1u64 << (id % 64)) != 0)
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|w| w.load(Ordering::Relaxed) == 0)
    }

    /// Empty the set, giving each identity to `f`, ascending (a word at a time: an identity added meanwhile is in this call or the next).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: k < 32 and b < 64, so k * 64 + b < 2048
    pub fn take(&self, mut f: impl FnMut(u32)) {
        for (k, w) in self.0.iter().enumerate() {
            let mut bits = w.swap(0, Ordering::Relaxed);
            while bits != 0 {
                let b = bits.trailing_zeros();
                bits &= bits - 1;
                f(k as u32 * 64 + b);
            }
        }
    }
}
