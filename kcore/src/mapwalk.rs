//! The walk over every mapping of a VMO's pages (T335 slice A, KERNEL-V1-SPEC 4.3: "a VMO knows its mappings"): one walker for the decommit's part B,
//! reclaim aging and swap-out, and for the walks that come after them.
//!
//! A change to pages `first .. first + pages` of a VMO (frames taken out of its index, accessed flags to be taken, a page leaving for swap) is made under
//! the family's lock; then every address space that may hold a translation of those pages, in the VMO or in a node below it (a PRIVATE or SNAPSHOT child
//! shows its source's pages), is visited **one at a time**: the caller takes that space's `AS` lock, then the family's, applies the change to that
//! space's mappings of that node (`AddressSpace::unmap_vmo_pages`, `age_vmo_pages`), shoots down the harts that ran the space (TLB2), lets go and passes
//! a switch point. The walker is the pure half: which `(node, owner)` comes next, read from the lists of mappings (ML1, `Vmos::maps`) under the family's
//! lock, with nothing held between two calls.
//!
//! **Node-major.** The cursor is `(node, owner)`: the nodes below the VMO (the VMO included) in **pre-order over the children's seats** (`Vmos::pre_next`, VID3: a node, then its
//! children by `Vmo::place`; a move of the cursor is a unit, and nothing climbs per node), and in each node the owners in ascending order whose window meets the walk's pages.
//! Each call costs what it looks at. The cursor holds its node as a `VmoRef` and no stack; a node freed under it costs nothing (it goes on from the parent, or for a hidden
//! parent that merged away from the grandparent at the parent's seat, never to a node it has passed), and only when its node and both anchors have gone does it begin again
//! from the VMO (`restarts`). **After two such restarts the walk goes by the scan of the family's slots** (VID4, OD418 (3): `Vmos::scan_next`), from the first: a slot is a node's
//! place for its life, no change to the family moves the slots a scan has passed, so the rest of the walk is monotone and ends whatever the family does (a node walked before
//! the restart is walked again once, which a visit allows: it is idempotent); a slot is a unit and so is each link climbed to see whether the node is below the VMO (one node's climb
//! is done in one hold, bounded by the family's nodes, as every climb after two restarts is). A whole walk is at most three passes of the subtree and one scan of the slots, so
//! O(subtree x 3 + slots + mapped nodes x depth + mappings), whatever the adversary does; a step of the scan does at most `WALK_BUDGET` units and the one climb it is in
//! the middle of, which is at most the family's nodes (one hold, as after two restarts every climb is). An owner that maps two nodes is visited twice: every apply is idempotent.
//!
//! **Why nothing is missed** (the reference is "every owner of every node", `kcore/tests/cow_rmap_model.rs`). Let the change be made at `t0`. A stale
//! translation of a changed page in space `S` was installed before `t0`, under `S`'s lock and the family's, inside a region of `S` on some node `n`
//! below the VMO whose window holds the page; so at `t0` `n`'s list has an entry of `S.owner` meeting the walk's pages, and `S.owner <= bound` (the
//! greatest owner below the VMO, read in the same hold as the change). Until the walk reaches `(n, S.owner)`:
//! * `n` stays below the VMO and keeps its place in the walk's order: a node's id is fixed for its life, a merge moves a child up into its hidden
//!   parent's place keeping the child's id, its base relative to the VMO **and the parent's seat among its siblings** (`Vmo::place`), and a SNAPSHOT puts a new
//!   hidden node over the source **in the source's seat** (the source keeps its own seat among the node's children), so a node the cursor has not reached is after it
//!   whichever of these happens under a paused walk, and one it has passed was visited; a node that dies had no mapping left. A node *the cursor stands on* that
//!   dies had no mapping and no child left: the cursor goes on from its parent (the next sibling after its seat) or, the parent being a hidden node that merges into its
//!   other child, from its grandparent at the parent's seat (`Vmos::pre_recover`); **what it passed is not walked again** (VID4): a node that took the dead node's seat
//!   is a survivor of a merge only when the dead node was a hidden one whose walk had not begun, or the hidden parent's other child when one followed the dead node,
//!   and those are walked, while a node at the seat of a plain node was made since the walk began and shows the changed state (`Anc::after`: a repeated SNAPSHOT and close of
//!   the node the cursor stands on walked its subtree again every round; `ksys/tests/family_walk_cost.rs` counts the same work after 10 rounds and after 40). It
//!   begins again from the VMO (`Pre::restarts`) only when the parent and the grandparent have both gone, which takes the death of two more nodes of the cursor's
//!   path each time; it skips none;
//! * `S`'s entries on `n` that hold the page still meet the walk's pages however its regions are split, merged or rekeyed, and an unmap of them
//!   removes the translation with its own shootdown;
//! * a node made after `t0` (visited or not), an owner below the cursor that maps `n` afresh, an owner above `bound`: all are mappings
//!   made after `t0`, whose translations show the changed state.
//!
//! **A step budget (KW1, OD289 (3)).** One [`MapperWalk::next`] does at most [`WALK_BUDGET`] units of work (a move of the subtree cursor: a node entered, a sibling moved
//! to or a link climbed; an entry looked at) plus [`STEP_SLACK`] for the unit it was in the middle of, whatever the size of the family or of the list it is in. When
//! the budget is spent before a visit is found it answers [`WalkStep::NotYet`] with the cursor kept (the node and its place in the list): the caller
//! lets go of its locks, passes a switch point (a preemption point where its path has one) and calls again. A walk is the same visits in the same
//! order whatever the budget (`kcore/tests/cow_rmap_model.rs` runs every walk with a budget of 1 and of 2); the work of a whole walk is the sum of its
//! steps, each unit looked at once (`ksys/tests/family_walk_cost.rs` counts them at two sizes). The bound a walk reads in `new` is the greatest owner that has ever
//! mapped in the family (`Vmos::max_owner`), one word: it only spares the walk owners that mapped after the change, whose visit is idempotent.
//!
//! The walker allocates nothing and is `Copy`, so a caller keeps it in the record that carries the walk from one section to the next.

use crate::aspace::{PreStep, ScanStep, Vmos};

/// The work one `MapperWalk::next` does before it answers `WalkStep::NotYet` (KW1): moves of the subtree cursor (a node entered, a link climbed) and entries
/// looked at. A kernel constant; the cost of a hold of the family's lock in a walk, not the size of the family.
pub const WALK_BUDGET: u64 = 128;

/// What one step may do beyond its budget: the entry it is in the middle of when the budget is spent (each move of the cursor checks the budget first).
pub const STEP_SLACK: u64 = 2;

/// What one `MapperWalk::next` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkStep {
    /// The next `(node, owner)` to visit.
    Visit(Visit),
    /// The step's budget is spent: nothing was found yet, and the cursor is kept. Let go of every lock, pass a switch point and call `next` again.
    NotYet,
    /// The walk is over, and stays over.
    Done,
}

/// One step of a walk: the space of process `owner` has a region on node `node` whose window meets the walk's pages. `base` is the node's place under
/// the walked VMO: the VMO's page `p` is the node's page `p - base` (when `p >= base`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visit {
    pub owner: u64,
    pub node: crate::aspace::VmoRef,
    pub base: u64,
    first: u64,
    pages: u64,
}

impl Visit {
    /// The walk's pages as pages of this node: `(first, count)`, the part of `first .. first + pages` of the VMO the node shows.
    pub fn span(&self) -> (u64, u64) {
        node_window(self.first, self.pages, self.base)
            .map_or((0, 0), |(lo, hi)| (lo, hi.saturating_sub(lo)))
    }
}

impl Visit {
    /// Aging's window in this node (reclaim and swap-out, T321): `mask` names pages `leaf + i` of the walked VMO (bit `i`); the same pages of the node
    /// are `(first, mask >> up)` with bit `j` page `first + j` of the node, and the bits it answers move back up by `up`. `None`: the node starts past the
    /// leaf's 64 pages.
    pub fn age_window(&self, leaf: u64, mask: u64) -> Option<(u64, u64, u64)> {
        age_window(self.base, leaf, mask)
    }
}

/// `Visit::age_window` for a node at `base` under the walked VMO.
pub fn age_window(base: u64, leaf: u64, mask: u64) -> Option<(u64, u64, u64)> {
    if base <= leaf {
        Some((leaf.saturating_sub(base), mask, 0))
    } else {
        let up = base.saturating_sub(leaf);
        (up < 64).then(|| (0, mask >> up, up))
    }
}

/// The pages `first .. first + pages` of the walked VMO as pages `lo .. hi` of a node at `base`, `None` when the node shows none of them.
#[inline(never)]
fn node_window(first: u64, pages: u64, base: u64) -> Option<(u64, u64)> {
    let end = first.saturating_add(pages);
    if pages == 0 || end <= base {
        return None;
    }
    Some((first.saturating_sub(base), end.saturating_sub(base)))
}

/// The walk over every space that maps pages `first .. first + pages` of a VMO or of a node below it (the module's comment).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MapperWalk {
    vmo: u64,
    /// The walked VMO's uid (OD415): the walk is kept across sections, and each opens the family through `vmo()`, which checks it.
    uid: u64,
    first: u64,
    pages: u64,
    /// The greatest owner that had a mapping in the family when the walk began (in the hold that made the change).
    bound: u64,
    /// The subtree cursor: the node the walk is at (`Pre`'s node 0: none yet), its uid when the walk reached it (OD415: the walk is kept across sections, and a
    /// node's id may come back for another VMO, VID2, so the cursor checks that the id still names the same VMO, and a node that does not starts the walk again)
    /// and its base under the walked VMO.
    pre: crate::aspace::Pre,
    /// The node of `pre` is being walked: its list of mappings is looked at from `after`.
    active: bool,
    /// The last entry of the node looked at, `(owner, base)`; an owner visited has its whole run passed (`None`: none yet).
    after: (u64, u64),
    /// `after` holds an entry (`false`: none yet).
    has_after: bool,
    /// The walked VMO's own node is the only one (`own`): the walk ends with it.
    alone: bool,
    /// The walk restarted from the VMO twice (`Pre::restarts`) and now goes on by the scan of the family's slots (`Vmos::scan_next`), which no change moves (VID4, OD418 (3)).
    scan: bool,
    /// The slot the scan goes on from.
    slot: u32,
    done: bool,
    /// The work one `next` does (`WALK_BUDGET`; the model tests run tiny ones) and what the current call has done.
    budget: u32,
    spent: u32,
    /// What the walk has looked at so far: diagnostic only (the cost check of `cow_rmap_model.rs`); nothing decides by it.
    work: u32,
}

/// By hand: the derived one's frame is over KT13's bound.
impl core::fmt::Debug for MapperWalk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "MapperWalk {{ vmo: {:#x}, pages: {}+{}, bound: {}, at: ({:?}, {:?}), done: {} }}",
            self.vmo,
            self.first,
            self.pages,
            self.bound,
            self.pre,
            self.after_key(),
            self.done
        )
    }
}

impl MapperWalk {
    /// A walk that visits nothing (the place a caller keeps a walk in before it begins one). A constant, not a function: nothing builds one in a frame
    /// at run time (KT13).
    pub const EMPTY: MapperWalk = MapperWalk {
        vmo: 0,
        uid: 0,
        first: 0,
        pages: 0,
        bound: 0,
        pre: crate::aspace::Pre::START,
        active: false,
        after: (0, 0),
        has_after: false,
        alone: false,
        scan: false,
        slot: 0,
        done: true,
        budget: WALK_BUDGET as u32,
        spent: 0,
        work: 0,
    };

    /// Begin a walk over the mappings of pages `first .. first + pages` of VMO `vmo` and the nodes below it. **Call it under the family's lock in the
    /// same hold as the change the walk carries out**: the bound it reads is what makes a mapping made later safe to leave alone. Allocates nothing.
    pub fn new(vmos: &Vmos, vmo: u64, first: u64, pages: u64) -> MapperWalk {
        MapperWalk {
            vmo,
            uid: vmos.uid(vmo).unwrap_or(0),
            first,
            pages,
            bound: vmos.max_owner(),
            done: pages == 0,
            ..MapperWalk::EMPTY
        }
    }

    /// `new` for a VMO named by a `VmoRef` kept from an earlier section (a copy-log entry): when the id no longer names that VMO it has gone, and with it
    /// every translation of its pages, so the walk is empty (and still keeps the ref, for the one that ends it).
    pub fn new_of(vmos: &Vmos, vmo: crate::aspace::VmoRef, first: u64, pages: u64) -> MapperWalk {
        if vmos.uid(vmo.id) == Some(vmo.uid) {
            return MapperWalk::new(vmos, vmo.id, first, pages);
        }
        MapperWalk {
            vmo: vmo.id,
            uid: vmo.uid,
            ..MapperWalk::EMPTY
        }
    }

    /// A walk over the mappings of VMO `vmo`'s own node only, not the nodes below it (T335 slice C): a SNAPSHOT's write-protect of its source, whose
    /// children's translations of the pages it moved are read-only already (COW1: a translation of a page a VMO does not own is never writable), and a
    /// writeback's or a supply's of a VMO that has no child. Called, as `new`, in the hold that made the change.
    pub fn own(vmos: &Vmos, vmo: u64, first: u64, pages: u64) -> MapperWalk {
        let w = MapperWalk::new(vmos, vmo, first, pages);
        if w.done {
            return w;
        }
        MapperWalk {
            pre: crate::aspace::Pre::at(vmo, w.uid),
            active: true,
            after: (0, 0),
            has_after: false,
            alone: true,
            ..w
        }
    }

    /// The walked VMO.
    pub fn vmo(&self) -> crate::aspace::VmoRef {
        crate::aspace::VmoRef {
            id: self.vmo,
            uid: self.uid,
        }
    }

    /// **For the model tests only**: the same walk with a step budget of `n` units (at least 1).
    #[doc(hidden)]
    pub fn with_budget(mut self, n: u64) -> MapperWalk {
        self.budget = u32::try_from(n.max(1)).unwrap_or(u32::MAX);
        self
    }

    /// **For the model tests only** (a negative control): the same walk that ignores its budget, as `next` did before the budget.
    #[doc(hidden)]
    pub fn ignoring_budget(mut self) -> MapperWalk {
        self.budget = u32::MAX;
        self
    }

    /// **For the model tests only**: the same walk, going by the scan of the family's slots from its first step (as after two restarts).
    #[doc(hidden)]
    pub fn scanning(mut self) -> MapperWalk {
        self.scan = true;
        self
    }

    /// Does the walk go by the scan of the family's slots (it restarted from the VMO twice)?
    pub fn is_scanning(&self) -> bool {
        self.scan
    }

    /// The greatest owner the walk visits.
    pub fn bound(&self) -> u64 {
        self.bound
    }

    /// **For the tests only**: the node the cursor stands on (0: it has not begun).
    #[doc(hidden)]
    pub fn cursor_node(&self) -> u64 {
        self.pre.at_node().0
    }

    /// What the walk has looked at so far: moves of the subtree cursor and entries (the cost check).
    pub fn work(&self) -> u64 {
        u64::from(self.work)
    }

    fn after_key(&self) -> Option<(u64, u64)> {
        self.has_after.then_some(self.after)
    }

    fn set_after(&mut self, k: (u64, u64)) {
        self.after = k;
        self.has_after = true;
    }

    /// The walked pages of the VMO: `(first, count)`.
    pub fn range(&self) -> (u64, u64) {
        (self.first, self.pages)
    }

    /// Is the walk over?
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// How many times the walk started again from the VMO because the node it stood on, its parent and its grandparent had all gone (`Pre::restarts`).
    pub fn restarts(&self) -> u8 {
        self.pre.restarts()
    }

    /// The next step, under the family's lock (no address-space lock is needed: the lists are kept under both): a visit, `NotYet` (the step's budget
    /// is spent: the caller lets go, passes a switch point and calls again) or `Done`. Does at most `WALK_BUDGET + STEP_SLACK` units of work.
    pub fn next(&mut self, vmos: &Vmos) -> WalkStep {
        self.spent = 0;
        while !self.done {
            if self.active {
                match self.in_node(vmos) {
                    InNode::Found(v) => return WalkStep::Visit(v),
                    InNode::End => {}
                }
                self.active = false;
                if self.alone {
                    self.done = true;
                    break;
                }
            }
            if self.spent >= self.budget {
                return WalkStep::NotYet;
            }
            self.next_node(vmos);
        }
        WalkStep::Done
    }

    /// The whole walk in one go: the next visit, taking `NotYet` as nothing to let go of. **For the one-go forms where nothing runs between two visits
    /// (the host tests' and `ksys`'s `*_all`)**; the kernel's sections call `next` and end at `NotYet`.
    pub fn next_visit(&mut self, vmos: &Vmos) -> Option<Visit> {
        loop {
            match self.next(vmos) {
                WalkStep::Visit(v) => return Some(v),
                WalkStep::NotYet => {}
                WalkStep::Done => return None,
            }
        }
    }

    /// The next owner above the cursor (and not above the bound) in the node being walked whose window meets the walk's pages, within the budget
    /// (a frame of its own: KT13).
    #[inline(never)]
    fn in_node(&mut self, vmos: &Vmos) -> InNode {
        if !self.pre.is_live(vmos) {
            return InNode::End;
        }
        let Some(maps) = vmos.maps_of(self.pre.at_node().0) else {
            return InNode::End;
        };
        let Some(window) = node_window(self.first, self.pages, self.pre.at_node().2) else {
            return InNode::End;
        };
        self.scan(maps, window)
    }

    /// `in_node`'s look at the node's mappings from the cursor: the first owner whose entry meets `lo .. hi` (a frame of its own: KT13).
    #[inline(never)]
    fn scan(
        &mut self,
        maps: &crate::fmap::FMap<(u64, u64), crate::aspace::MapRef>,
        (lo, hi): (u64, u64),
    ) -> InNode {
        use core::ops::Bound::{Excluded, Unbounded};
        let from = match self.after_key() {
            Some(k) => Excluded(k),
            None => Unbounded,
        };
        for (&(o, b), m) in maps.range((from, Unbounded)) {
            self.work = self.work.saturating_add(1);
            self.spent = self.spent.saturating_add(1);
            if o > self.bound {
                break;
            }
            if m.vmo_page < hi && lo < m.vmo_page.saturating_add(m.pages) {
                // (the owner's other entries in this node are passed: one visit of an owner for each node)
                self.set_after((o, u64::MAX));
                return InNode::Found(self.visit(o));
            }
            self.set_after((o, b));
            if self.spent >= self.budget {
                // (the budget ends in the middle of an owner's run. A merge of the owner's regions (`merge_pair` keeps the lower key) can grow an entry the
                // cursor has passed over a later one that meets the pages, which a resume past the entry would never see: so the owner is visited now,
                // whether or not an entry passed met the pages: a visit covers all the owner's regions of the node, and is idempotent. The run's rest is
                // passed)
                self.set_after((o, u64::MAX));
                return InNode::Found(self.visit(o));
            }
        }
        InNode::End
    }

    /// The visit of owner `o` in the node the walk is in. A frame of its own (KT13).
    #[inline(never)]
    fn visit(&self, o: u64) -> Visit {
        Visit {
            owner: o,
            node: crate::aspace::VmoRef {
                id: self.pre.at_node().0,
                uid: self.pre.at_node().1,
            },
            base: self.pre.at_node().2,
            first: self.first,
            pages: self.pages,
        }
    }

    /// Move to the next node below the VMO that has a mapping showing the walk's pages, or end the walk, within the budget left (a frame of its own: KT13).
    /// A step that spends the budget ends with the cursor where it stopped.
    #[inline(never)]
    fn next_node(&mut self, vmos: &Vmos) {
        let end = self.first.saturating_add(self.pages);
        let mut left = u64::from(self.budget.saturating_sub(self.spent));
        if self.scan {
            return self.next_scanned(vmos, end, &mut left);
        }
        loop {
            let before = left;
            let step = vmos.pre_next(self.vmo(), end, &mut self.pre, &mut left);
            let used = before.saturating_sub(left);
            let used32 = u32::try_from(used).unwrap_or(u32::MAX);
            self.work = self.work.saturating_add(used32);
            self.spent = self.spent.saturating_add(used32);
            if self.pre.restarts() >= crate::aspace::RESTARTS_BEFORE_ONE_HOLD {
                // (the cursor's node and both its anchors went twice: every further restart would walk what was walked again; the slots do not move, so the rest of the
                // walk goes by them, from the first, and a node walked already is walked again once, which a visit allows)
                self.scan = true;
                self.slot = 0;
                return;
            }
            match step {
                PreStep::Node(id, uid, base) => {
                    // (a hidden node is never mapped; a node with an empty list has nothing to visit; one that starts past the pages shows none of them)
                    let mapped = vmos
                        .maps_of(id)
                        .is_some_and(|m| !m.is_empty() && vmos.uid(id) == Some(uid));
                    if mapped && base < end {
                        self.active = true;
                        self.has_after = false;
                        return;
                    }
                }
                PreStep::End => {
                    self.done = true;
                    return;
                }
                PreStep::More => return,
            }
        }
    }

    /// `next_node` by the scan of the family's slots: the next mapped node below the VMO at a slot after the last one, within the budget left (a frame of its own: KT13).
    #[inline(never)]
    fn next_scanned(&mut self, vmos: &Vmos, end: u64, left: &mut u64) {
        let before = *left;
        let mut climbed = 0u64;
        let step = vmos.scan_next(self.vmo(), end, self.slot as usize, (left, &mut climbed));
        let used = u32::try_from(before.saturating_sub(*left)).unwrap_or(u32::MAX);
        // (what the climbs looked at is work whether or not the budget had it: one node's climb is done in one hold)
        let looked = u32::try_from(climbed.max(u64::from(used))).unwrap_or(u32::MAX);
        self.work = self.work.saturating_add(looked);
        self.spent = self.spent.saturating_add(used);
        match step {
            ScanStep::Found(i, id, uid, base) => {
                self.slot = u32::try_from(i.saturating_add(1)).unwrap_or(u32::MAX);
                self.pre.put_on(id, uid, base);
                self.active = true;
                self.has_after = false;
            }
            ScanStep::More(i) => self.slot = u32::try_from(i).unwrap_or(u32::MAX),
            ScanStep::End => self.done = true,
        }
    }
}

/// What `MapperWalk::in_node` found.
enum InNode {
    Found(Visit),
    End,
}
